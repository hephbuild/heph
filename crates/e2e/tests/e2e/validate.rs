//! `heph validate` over a whole workspace, through the engine the command
//! builds (error-reporting D8, CLI-17 / STAGE-21): each problem is one box,
//! drawn as `heph run` draws a failure's, and one `--json` object with
//! `run --json`'s fields.
//!
//! One test per kind of problem:
//!
//! | check             | test                                                |
//! |-------------------|-----------------------------------------------------|
//! | `link`            | `validate_box_is_runs_box_less_its_took_down_row`,  |
//! |                   | `validate_reports_each_cause_once`                  |
//! | `codegen_overlap` | `validate_reports_a_codegen_overlap`                |
//! | `gitignore`       | `validate_skips_gitignore_check_without_codegen`    |
//! | `listed_facts`    | `listed_facts::validate_boxes_a_listed_fact_lie`    |
//! | `shadowed_check`  | `validate_locates_a_shadowed_check`                 |

use heph::commands::GlobalOptions;
use heph::commands::errors::{BoxRequest, FailedTargets};
use heph::commands::validate::{Check, ValidateProblem, Validated, validate_workspace_at};
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::tui::failure_rows::took_down_row;
use std::sync::Arc;

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\ntelemetry:\n  enabled: false\n";

/// The workspace made of `files`.
fn workspace(files: &[(&str, &str)]) -> hcore::fsutil::TempDir {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    for (path, content) in files {
        let abs = dir.path().join(path);
        std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
        std::fs::write(&abs, content).expect("write");
    }
    dir
}

/// Validate the workspace made of `files`.
async fn validate(files: &[(&str, &str)]) -> Validated {
    let dir = workspace(files);
    validate_workspace_at(dir.path()).await.expect("validate")
}

/// How many of `problems` say `needle` in their `error`.
fn count(problems: &[ValidateProblem], needle: &str) -> usize {
    problems.iter().filter(|p| p.error.contains(needle)).count()
}

/// How many of `lines` say `needle`.
fn count_lines(lines: &[String], needle: &str) -> usize {
    lines.iter().filter(|l| l.contains(needle)).count()
}

/// D8: validate draws a failure its link check met with `heph run`'s box:
/// what `heph run //a:top` reports for the same broken BUILD file is
/// validate's box plus exactly one row, `took down: //a:top`, drawn from the
/// run's typed `took_down` fact. That row says what the failure skipped in
/// that run, so validate, which runs nothing, has none. Before, validate
/// printed the error's chain, with the engine's boundary names
/// (`get_def: //a:top: get spec: …`).
#[tokio::test]
async fn validate_box_is_runs_box_less_its_took_down_row() {
    let dir = workspace(&[
        (".hephconfig", CONFIG),
        (
            "a/BUILD",
            r#"target(name = "top", driver = "bash", run = "true", deps = ["//b:missing"])"#,
        ),
        ("b/BUILD", "x = undefined_one\n"),
    ]);
    let root = dir.path();
    let validated = validate_workspace_at(root).await.expect("validate");

    // `heph run //a:top`, on an engine of its own.
    let (engine, _shutdown, _) =
        heph::commands::bootstrap::new_validate_engine_at(root, &GlobalOptions::default(), None)
            .expect("engine");
    let rs = engine.new_state_with_events(false, None);
    let res = Arc::clone(&engine)
        .result(
            rs.clone(),
            &Matcher::Addr(parse_addr("//a:top").expect("addr")),
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(
        res.is_err() || res.is_ok_and(|b| !b.errors.is_empty()),
        "//a:top fails"
    );
    let failures = rs.failures();
    let [failure] = failures.as_slice() else {
        panic!("one failure: {failures:#?}");
    };
    let took_down = failure.record.took_down.as_ref().expect("took_down");
    assert_eq!(took_down.named, ["//a:top"]);
    assert_eq!(took_down.total, 1);
    // A box row is indented by two spaces.
    let took_down_row = format!("  {}\n", took_down_row(took_down).expect("a took-down row"));
    let mut printed = Vec::new();
    drop(FailedTargets::reported_in(
        failures,
        None,
        &std::collections::HashSet::new(),
        &mut printed,
        false,
        BoxRequest {
            root: Some(root.to_path_buf()),
            stopped: None,
            log_lines: rs.log_tail_lines(),
        },
    ));
    let run = String::from_utf8(printed).expect("utf-8");

    let text = validated.text.as_deref().expect("validate's text");
    let validate_box = text
        .strip_suffix("\nerror: validation failed: 1 problem\n")
        .unwrap_or_else(|| panic!("one box, then the count:\n{text}"));
    assert_eq!(
        run,
        format!("{validate_box}{took_down_row}"),
        "validate printed:\n{text}"
    );
    let [p] = validated.view.problems.as_slice() else {
        panic!("one problem: {:#?}", validated.view.problems);
    };
    assert_eq!(p.check, Check::Link);
    assert_eq!(p.addr, None);
    assert_eq!(p.file.as_deref(), Some("b/BUILD"));
    assert_eq!(
        p.location.as_ref().map(ToString::to_string).as_deref(),
        Some("b/BUILD:1:5")
    );
}

/// CLI-17 / STAGE-21: a cause reached from several targets, and by several of
/// validate's checks, was listed once per path: four problems for one broken
/// BUILD file, and a `codegen:` warning for each target it broke.
#[tokio::test]
async fn validate_reports_each_cause_once() {
    let Validated { view, text } = validate(&[
        (".hephconfig", CONFIG),
        (
            "a/BUILD",
            r#"
target(name = "top", driver = "bash", run = "true", deps = ["//b:missing"])
target(name = "other", driver = "bash", run = "true", deps = ["//b:missing"])
"#,
        ),
        ("b/BUILD", "x = undefined_one\n"),
        ("c/BUILD", r#"target(name = "t", driver = "bash", run = 1)"#),
        ("d/BUILD", r#"target(name = "u", driver = "nosuchdriver")"#),
    ])
    .await;
    let problems = &view.problems;
    for cause in [
        "Variable `undefined_one` not found",
        "expected string or [string], got: 1",
        "nosuchdriver",
    ] {
        assert_eq!(count(problems, cause), 1, "{cause} once in {problems:#?}");
        assert_eq!(
            count_lines(&view.warnings, cause),
            0,
            "{cause} not warned: {:#?}",
            view.warnings
        );
    }
    assert_eq!(problems.len(), 3, "one problem per cause: {problems:#?}");
    assert!(problems.iter().all(|p| p.check == Check::Link));
    // Each named by its culprit, never by an engine boundary.
    let named: Vec<_> = problems
        .iter()
        .map(|p| p.addr.clone().or_else(|| p.file.clone()))
        .collect();
    assert_eq!(
        named,
        [
            Some("b/BUILD".to_owned()),
            Some("//c:t".to_owned()),
            Some("//d:u".to_owned())
        ]
    );
    let text = text.expect("validate failed");
    assert!(!text.contains("get_def"), "{text}");
    assert!(
        text.ends_with("error: validation failed: 3 problems\n"),
        "{text}"
    );
}

/// CLI-17: a fresh workspace with no codegen target and no `.gitignore`
/// failed validate until `heph tool codegen gitignore` wrote an empty section.
/// A stale section is a `gitignore` problem about `.gitignore`.
#[tokio::test]
async fn validate_skips_gitignore_check_without_codegen() {
    let Validated { view, text } = validate(&[
        (".hephconfig", CONFIG),
        (
            "p/BUILD",
            r#"target(name = "t", driver = "bash", run = "true")"#,
        ),
    ])
    .await;
    assert_eq!(view.problems, Vec::new());
    assert_eq!(view.warnings, Vec::<String>::new());
    assert_eq!(text, None);

    // A section left behind by codegen targets that are gone is still stale.
    let Validated { view, text } = validate(&[
        (".hephconfig", CONFIG),
        (
            "p/BUILD",
            r#"target(name = "t", driver = "bash", run = "true")"#,
        ),
        (
            ".gitignore",
            &format!(
                "{}\n/p/gen.rs\n{}\n",
                heph::htwalk::gitignore_section::BEGIN_MARKER,
                heph::htwalk::gitignore_section::END_MARKER
            ),
        ),
    ])
    .await;
    let [p] = view.problems.as_slice() else {
        panic!("one problem: {:#?}", view.problems);
    };
    assert_eq!(p.check, Check::Gitignore);
    assert_eq!(p.file.as_deref(), Some(".gitignore"));
    assert_eq!((p.addr.as_deref(), p.stage), (None, None));
    let text = text.expect("validate failed");
    assert!(text.starts_with("✗ .gitignore\n"), "{text}");
}

/// Two `codegen = "copy"` targets writing one file: a `codegen_overlap`
/// problem about the first, naming both.
#[tokio::test]
async fn validate_reports_a_codegen_overlap() {
    let copy = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", run = "true > $OUT", out = "gen.txt", codegen = "copy")
"#
        )
    };
    let build = format!("{}{}", copy("a"), copy("b"));
    let Validated { view, text } = validate(&[(".hephconfig", CONFIG), ("p/BUILD", &build)]).await;
    let overlaps: Vec<_> = view
        .problems
        .iter()
        .filter(|p| p.check == Check::CodegenOverlap)
        .collect();
    let [p] = overlaps.as_slice() else {
        panic!("one overlap: {:#?}", view.problems);
    };
    assert_eq!(p.addr.as_deref(), Some("//p:a"));
    assert!(p.error.contains("//p:b"), "{p:#?}");
    assert_eq!(p.stage, None);
    let text = text.expect("validate failed");
    assert!(text.contains("✗ //p:a\n"), "{text}");
}

/// A target that shadows a BUILD-file check: a `shadowed_check` problem at
/// the declaration, a typed location both outputs carry: the box's excerpt
/// and `--json`'s `location`.
#[tokio::test]
async fn validate_locates_a_shadowed_check() {
    let Validated { view, text } = validate(&[
        (".hephconfig", CONFIG),
        (
            "p/BUILD",
            "# a comment\ntarget(name = \"build-format\", driver = \"bash\", run = \"true\")\n",
        ),
    ])
    .await;
    let [p] = view.problems.as_slice() else {
        panic!("one problem: {:#?}", view.problems);
    };
    assert_eq!(p.check, Check::ShadowedCheck);
    assert_eq!(p.addr.as_deref(), Some("//p:build-format"));
    assert_eq!(
        p.location.as_ref().map(ToString::to_string).as_deref(),
        Some("p/BUILD:2:1")
    );
    let text = text.expect("validate failed");
    assert!(text.starts_with("✗ //p:build-format\n"), "{text}");
    assert!(text.contains("╭─[p/BUILD:2:1]"), "the excerpt: {text}");
}
