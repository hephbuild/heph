//! "Did you mean": an error that names an unknown thing suggests the nearest
//! known one, as `DidYouMean` hints on the recorded failure's diagnostic. The
//! function that finds the nearest name is unit-tested in `hcore::suggest`.
//! These tests pin what each error site gives it and what the record carries.

use crate::source_location::{at, fail, loc, one, t, text, triple, ws_with};
use hcore::diagnostic::{Hint, HintKind, Stage};

/// The record's hints of `kind`, as text.
fn hints(f: &hplugin::error::TargetFailure, kind: HintKind) -> Vec<String> {
    f.record
        .diagnostic
        .hints
        .iter()
        .filter(|h| h.kind == kind)
        .map(|h| h.text.clone())
        .collect()
}

/// An unknown option of an in-process driver is a diagnostic that names the
/// driver, the nearest option and the valid ones. It still points at the
/// misspelled keyword.
#[tokio::test]
async fn unknown_option_suggests_nearest_option() {
    let (ws, src) = ws_with("dep = []");
    let f = fail(&ws, "//c:y").await;
    let d = &f.record.diagnostic;
    assert_eq!(d.stage, Stage::Parse, "{}", text(&f));
    assert_eq!(d.message, "unknown option `dep` for driver `bash`");
    assert_eq!(
        d.hints.first(),
        Some(&Hint::new(HintKind::DidYouMean, "deps"))
    );
    let valid = hints(&f, HintKind::ValidValues);
    assert!(
        valid
            .first()
            .is_some_and(|v| v.starts_with("valid options: ")),
        "{valid:?}"
    );
    assert_eq!(
        triple(loc(&f)),
        at("c/BUILD", &src, "dep ="),
        "{}",
        text(&f)
    );
    // The diagnostic already says what the error under it says, so that error
    // is not shown again as a cause.
    assert!(d.restates_source);
    assert_eq!(f.record.causes, Vec::<String>::new());
}

/// For a driver name that no plugin registered, the error suggests the nearest
/// registered one, and still points at the `driver` option.
#[tokio::test]
async fn unknown_driver_suggests_nearest() {
    let src = "# y\ntarget(name = \"y\", driver = \"bsh\", run = \"x\")\n";
    let ws = crate::common::Workspace::new();
    ws.write_build_file("c", src);
    let f = fail(&ws, "//c:y").await;
    assert_eq!(f.record.diagnostic.message, "driver not found: bsh");
    assert_eq!(hints(&f, HintKind::DidYouMean), vec!["bash".to_owned()]);
    assert_eq!(
        triple(loc(&f)),
        at("c/BUILD", src, "driver"),
        "{}",
        text(&f)
    );
    // The diagnostic already says what the error under it says, so that error
    // is not shown again as a cause.
    assert!(f.record.diagnostic.restates_source);
    assert_eq!(f.record.causes, Vec::<String>::new());
}

/// For a misspelled plugin option in `.hephconfig`, the error names the nearest
/// option when the engine applies the plugin, and still lists the allowed ones.
#[tokio::test]
async fn plugin_option_typo_suggests() {
    use heph::commands::bootstrap;
    use heph::engine::{ConfigYamlExt as _, Engine, config_yaml};

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::write(
        root.join(".hephconfig"),
        "plugins:\n  - builtin: buildfile\n    options:\n      pattern: [BUILD]\n",
    )
    .expect("write .hephconfig");
    let file = config_yaml::load_from_root(root).expect("load .hephconfig");
    let config = file.resolve(root).expect("resolve config");
    let home = config.home_dir.to_path_buf();
    let mut e = Engine::new(config).expect("engine");
    bootstrap::register_builtin_plugins(&mut e, &home).expect("builtin plugins");
    bootstrap::register_builtin_factories(&mut e, &home).expect("builtin factories");
    let err = e
        .register_plugins(&file.plugins)
        .expect_err("a typo'd option is refused");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("unknown option `pattern`; did you mean `patterns`? (allowed: patterns, "),
        "{msg}"
    );
}

/// A BUILD file calling `print` with a string, an int and a list, on line 2.
const PRINTS: &str = concat!(
    "# y\n",
    "print(\"hello\", 42, [1])\n",
    r#"target(name = "y", driver = "bash", run = "echo ok > $OUT", out = "o.txt")"#,
    "\n",
);

/// `print` exists, and an ordinary run (no debug logging) shows nothing of it.
#[tokio::test]
async fn print_silent_in_ordinary_run() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file("c", PRINTS);
    let (res, log) = crate::codegen_index_write::capture_logs(
        tracing_subscriber::filter::LevelFilter::INFO,
        ws.run("//c:y"),
    )
    .await;
    res.expect("a BUILD file calling print evaluates");
    assert!(!log.contains("hello"), "{log}");
}

/// With debug logging, `print` gives one debug line with the call's file and
/// line. Its values are joined as starlark's `print` joins them.
#[tokio::test]
async fn print_debug_line_with_file_line() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file("c", PRINTS);
    let (res, log) = crate::codegen_index_write::capture_logs(
        tracing_subscriber::filter::LevelFilter::DEBUG,
        ws.run("//c:y"),
    )
    .await;
    res.expect("run");
    let lines: Vec<&str> = log.lines().filter(|l| l.contains("hello 42 [1]")).collect();
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().copied().unwrap_or_default();
    assert!(line.contains("DEBUG"), "{line}");
    assert!(line.contains("site=c/BUILD:2"), "{line}");
}
/// Requests `a` by address in request `rs`, as `heph run //p:x` does, and
/// returns the failures it recorded. A matcher would not do: it is a query,
/// which skips an address that does not exist.
async fn missing_in(
    ws: &htestkit::Workspace,
    rs: &std::sync::Arc<heph::engine::request_state::RequestState>,
    a: &str,
) -> Vec<std::sync::Arc<hplugin::error::TargetFailure>> {
    let res = std::sync::Arc::clone(&ws.engine)
        .result_addr(
            rs.clone(),
            &crate::source_location::addr(a),
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "{a} must fail");
    rs.take_failures()
}

/// [`missing_in`] in a fresh request: its one failure, which blames `a`.
async fn missing(
    ws: &htestkit::Workspace,
    a: &str,
) -> std::sync::Arc<hplugin::error::TargetFailure> {
    let rs = ws.engine.new_state_with_events(false, None);
    one(missing_in(ws, &rs, a).await, a)
}

/// `c/BUILD` defining a bash target per name, in this order.
fn c_with(names: &[&str]) -> crate::common::Workspace {
    let src: Vec<String> = names.iter().map(|n| t(n, "")).collect();
    let ws = crate::common::Workspace::new();
    ws.write_build_file("c", &src.join("\n"));
    ws
}

/// For a target missing from a package that exists, the error keeps its message
/// and suggests the nearest target as a full address. Then it lists at most 5 of
/// the package's targets and counts the rest.
#[tokio::test]
async fn missing_target_suggests_nearest_and_lists_5() {
    let ws = c_with(&["test", "build", "lint", "fmt", "deploy", "docs", "bench"]);
    let f = missing(&ws, "//c:biuld").await;
    assert_eq!(
        f.record.diagnostic.message,
        "target not found: //c:biuld",
        "{}",
        text(&f)
    );
    assert_eq!(
        hints(&f, HintKind::DidYouMean),
        vec!["//c:build".to_owned()]
    );
    assert_eq!(
        hints(&f, HintKind::ValidValues),
        vec![
            "targets in //c: bench, build, deploy, docs, fmt, … (+2 more); \
             `heph query all //c` lists them all"
                .to_owned()
        ]
    );
}

/// When all of a package's targets fit in the listing, the error names no
/// command to list the rest.
#[tokio::test]
async fn missing_target_short_listing_names_no_command() {
    let ws = c_with(&["test", "build"]);
    let f = missing(&ws, "//c:biuld").await;
    assert_eq!(
        hints(&f, HintKind::ValidValues),
        vec!["targets in //c: build, test".to_owned()]
    );
}

/// How many times a provider's `list` ran.
type Lists = std::sync::Arc<std::sync::atomic::AtomicUsize>;

/// A static provider misbehaving as `faults` says, with the bash driver; and
/// its [`Lists`].
fn faulty(
    targets: Vec<heph::pluginstatictarget::Target>,
    faults: heph::engine::fault_provider::Faults,
) -> (htestkit::Workspace, Lists) {
    let provider =
        heph::engine::fault_provider::FaultProvider::new(targets, faults).expect("provider");
    let lists = provider.list_calls();
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace")
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()
        .expect("build workspace");
    (ws, lists)
}

fn bash(a: &str, labels: &[&str]) -> heph::pluginstatictarget::Target {
    heph::pluginstatictarget::Target {
        addr: a.to_owned(),
        driver: "bash".to_owned(),
        run: Some("echo ok > $OUT".to_owned()),
        out: std::collections::HashMap::from([(String::new(), vec!["out.txt".to_owned()])]),
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
        ..Default::default()
    }
}

/// A listed candidate that does not resolve is dropped by the selection. That
/// not-found is not a failure and records nothing, so nothing is listed for a
/// suggestion: the run lists the package once, for its walk.
#[tokio::test]
async fn a_dropped_candidate_lists_nothing_for_suggestions() {
    use std::sync::atomic::Ordering;
    // A label run's `list` calls, with these phantoms listed.
    async fn label_run(vanished: &[&str]) -> (usize, htestkit::Workspace, Lists) {
        let (ws, lists) = faulty(
            vec![bash("//a:real", &["x"])],
            heph::engine::fault_provider::Faults {
                vanished: vanished
                    .iter()
                    .map(|a| (crate::source_location::addr(a), vec!["x".to_owned()]))
                    .collect(),
                facts_unknown: true,
                ..Default::default()
            },
        );
        let rs = ws.engine.new_state_with_events(false, None);
        let batch = std::sync::Arc::clone(&ws.engine)
            .result(
                rs.clone(),
                &heph::htmatcher::Matcher::Label("x".to_owned()),
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await
            .expect("the run succeeds");
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        assert!(rs.take_failures().is_empty(), "nothing recorded");
        // A walk that resolves each candidate's def (`heph validate`'s
        // overlap check) drops the phantom the same way.
        let rs = ws.engine.new_state_with_events(false, None);
        std::sync::Arc::clone(&ws.engine)
            .codegen_copy_overlaps(
                rs.clone(),
                &heph::htmatcher::Matcher::Label("x".to_owned()),
                heph::engine::Discovery::Complete,
            )
            .await
            .expect("the overlap check succeeds");
        assert!(rs.take_failures().is_empty(), "nothing recorded");
        (lists.load(Ordering::SeqCst), ws, lists)
    }
    let (walk, _, _) = label_run(&[]).await;
    let (phantom, ws, lists) = label_run(&["//a:ghost"]).await;
    assert_eq!(phantom, walk, "list calls beyond the walk's");

    // A successful run of one address walks nothing, and lists nothing.
    let rs = ws.engine.new_state_with_events(false, None);
    std::sync::Arc::clone(&ws.engine)
        .result_addr(
            rs,
            &crate::source_location::addr("//a:real"),
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .expect("//a:real builds");
    assert_eq!(lists.load(Ordering::SeqCst), phantom, "list calls");
}

/// A suggestion builds and reads nothing. So a provider that needs a callback to
/// list (go reads `states_under` for its variants) cannot list for one. The
/// listing fails, and nothing is suggested, because a name from an incomplete
/// list could be wrong.
#[tokio::test]
async fn a_listing_that_needs_a_callback_suggests_nothing() {
    let (ws, _) = faulty(
        vec![bash("//p:build", &[])],
        heph::engine::fault_provider::Faults {
            list_reads_states_under: true,
            ..Default::default()
        },
    );
    let f = missing(&ws, "//p:biuld").await;
    assert_eq!(
        f.record.diagnostic.message,
        "target not found: //p:biuld",
        "{}",
        text(&f)
    );
    assert!(f.record.diagnostic.hints.is_empty(), "{}", text(&f));
}

/// `LISTING_TIMEOUT` bounds the listing for a not-found. A slower listing
/// suggests nothing, and the failure is recorded when the bound passes, not when
/// the listing finishes. The same provider with a fast listing gives a
/// suggestion, so the timeout is what leaves the hints empty.
#[tokio::test]
async fn a_slow_listing_times_out_and_suggests_nothing() {
    let slow = std::time::Duration::from_secs(30);
    let prompt = |slow_list| {
        faulty(
            vec![bash("//p:build", &[])],
            heph::engine::fault_provider::Faults {
                slow_list,
                ..Default::default()
            },
        )
    };
    let (ws, _) = prompt(None);
    let f = missing(&ws, "//p:biuld").await;
    assert_eq!(
        hints(&f, HintKind::DidYouMean),
        ["//p:build"],
        "{}",
        text(&f)
    );

    let (ws, lists) = prompt(Some(("p".to_owned(), slow)));
    let started = std::time::Instant::now();
    let f = missing(&ws, "//p:biuld").await;
    let took = started.elapsed();
    assert!(
        lists.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the listing ran"
    );
    assert!(
        took < slow / 2,
        "the failure waited {took:?} on its suggestion's listing"
    );
    assert_eq!(
        f.record.diagnostic.message,
        "target not found: //p:biuld",
        "{}",
        text(&f)
    );
    assert!(f.record.diagnostic.hints.is_empty(), "{}", text(&f));
}

/// For a missing declared dependency, the declarer's record names the nearest
/// target in the dependency's package. It has only the hint, and no listing.
#[tokio::test]
async fn missing_dep_suggests_nearest_hints_only() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file(
        "c",
        &format!("{}\n{}", t("build", ""), t("y", r#"deps = ["//c:biuld"]"#)),
    );
    let f = fail(&ws, "//c:y").await;
    assert!(
        f.record
            .diagnostic
            .message
            .starts_with("//c:y depends on //c:biuld, which no provider defines ("),
        "{}",
        text(&f)
    );
    assert_eq!(
        hints(&f, HintKind::DidYouMean),
        vec!["//c:build".to_owned()]
    );
    assert!(hints(&f, HintKind::ValidValues).is_empty(), "{}", text(&f));
}

/// The request's own walk memoized the packages, and shows that the package of
/// `//libb:a` does not exist. The error says so, and suggests the nearest
/// package, `//lib`, with the target name kept.
#[tokio::test]
async fn missing_package_suggests_from_memoized_packages() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file("lib", &t("a", ""));
    ws.write_build_file("other", &t("a", ""));
    let rs = ws.engine.new_state_with_events(false, None);
    let all = heph::htmatcher::Matcher::PackagePrefix("".into());
    let packages = ws.engine.packages(&all, &rs).await.expect("packages");
    assert!(packages.iter().any(|p| p == "lib"), "{packages:?}");
    let f = one(missing_in(&ws, &rs, "//libb:a").await, "//libb:a");
    assert_eq!(
        f.record.diagnostic.message,
        "no package //libb",
        "{}",
        text(&f)
    );
    assert_eq!(hints(&f, HintKind::DidYouMean), vec!["//lib:a".to_owned()]);
}

/// With no memoized packages, no walk proves that the package of `//libb:a` is
/// absent. So the message is the plain not-found, and nothing is suggested.
#[tokio::test]
async fn missing_package_nothing_memoized_no_suggestion() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file("lib", &t("a", ""));
    let f = missing(&ws, "//libb:a").await;
    assert_eq!(
        f.record.diagnostic.message,
        "target not found: //libb:a",
        "{}",
        text(&f)
    );
    assert!(f.record.diagnostic.hints.is_empty(), "{}", text(&f));
}

/// A suggestion, for a root or for a declared dependency, never walks the
/// workspace for packages (`list_packages`), and never builds.
#[tokio::test]
async fn suggestion_never_calls_list_packages() {
    use heph::engine::fault_provider::{FaultProvider, Faults};
    use heph::pluginstatictarget::Target;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    let bash = |a: &str, deps: &[&str]| Target {
        addr: a.to_owned(),
        driver: "bash".to_owned(),
        run: Some("echo ok > $OUT".to_owned()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_owned()])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_owned()).collect(),
        )]),
        ..Default::default()
    };
    let provider = FaultProvider::new(
        vec![bash("//p:build", &[]), bash("//p:y", &["//p:biuld"])],
        Faults::default(),
    )
    .expect("provider");
    let packages = provider.list_packages_calls();
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace")
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()
        .expect("build workspace");
    for a in ["//p:biuld", "//p:y"] {
        let f = missing(&ws, a).await;
        assert_eq!(
            hints(&f, HintKind::DidYouMean),
            vec!["//p:build".to_owned()],
            "{a}: {}",
            text(&f)
        );
    }
    assert_eq!(packages.load(Ordering::SeqCst), 0, "package walks");
}

/// When the package's file does not evaluate, the error is the evaluation's
/// failure, unchanged, and nothing is suggested.
#[tokio::test]
async fn broken_build_package_no_suggestion_error_intact() {
    let ws = crate::common::Workspace::new();
    ws.write_build_file("c", &format!("{}\nfail(\"boom\")\n", t("build", "")));
    let rs = ws.engine.new_state_with_events(false, None);
    let failures = missing_in(&ws, &rs, "//c:biuld").await;
    assert_eq!(failures.len(), 1, "one failure");
    let f = failures.first().expect("one failure");
    assert_eq!(f.record.file.as_deref(), Some("c/BUILD"), "{}", text(f));
    assert!(f.record.diagnostic.message.contains("boom"), "{}", text(f));
    assert!(f.record.diagnostic.hints.is_empty(), "{}", text(f));
}
