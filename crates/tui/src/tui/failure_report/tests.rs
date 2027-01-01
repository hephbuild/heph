use super::*;
use hcore::diagnostic::Diagnostic;
use hcore::events::{ExitData, LeftBehindData, NotWrittenCause, TimedOutData};

/// A frozen diff of `lines`, each with its op.
fn frozen(lines: &[(DiffOp, &str)]) -> FrozenDiff {
    lines
        .iter()
        .map(|(op, text)| DiffLine::new(*op, *text))
        .collect()
}

/// A slot at `dir` holding `log` as its `log.txt`, filled as `fill_id`; the
/// reference a record keeps to it, expecting `want`.
fn slot(dir: &Path, fill_id: Option<&str>, want: Option<&str>, log: &str) -> LogRef {
    std::fs::create_dir_all(dir).expect("slot dir");
    let manifest = match fill_id {
        Some(id) => format!(r#"{{"version":1,"fill_id":"{id}"}}"#),
        None => r#"{"version":1}"#.to_owned(),
    };
    std::fs::write(dir.join(failure_log::MANIFEST), manifest).expect("manifest");
    std::fs::write(dir.join(failure_log::LOG), log).expect("log");
    LogRef {
        path: Some(dir.join(failure_log::LOG).display().to_string()),
        fill_id: want.map(str::to_owned),
        lines: 0,
        memory_tail: None,
    }
}

fn target(addr: &str, d: Diagnostic) -> FailureRecord {
    FailureRecord {
        addr: Some(addr.to_owned()),
        entry: addr.to_owned(),
        path: vec![addr.to_owned()],
        ..FailureRecord::new(d.with_addr(addr))
    }
}

fn loc(file: &str, line: u32, col: u32) -> SourceLoc {
    SourceLoc::checked(file.to_owned(), line, col).expect("relative")
}

fn ctx(root: &Path, mode: RenderMode) -> RenderCtx {
    RenderCtx {
        source_root: Some(root.to_path_buf()),
        mode,
        ..RenderCtx::default()
    }
}

const MODES: [RenderMode; 2] = [RenderMode::Line, RenderMode::Report];

const P_BUILD: &str = "target(\n    name = \"t\",\n    driver = \"exec\",\n    dep = [],\n)\n";

/// The box and the line of a streamed run lead to `heph inspect network`, once.
/// They do not if the machine has nothing to add, or for a state that this heph
/// does not know.
#[test]
fn a_failure_leads_to_the_network_command() {
    use hcore::failure::NetworkData as D;

    let mut rec = target("//p:t", Diagnostic::new(Stage::Run, "boom"));
    let shown = |rec: &FailureRecord| {
        let ctx = RenderCtx::default();
        [render_box(rec, &ctx), streamed_exec_line(rec, &ctx)]
    };
    for (state, what) in [
        (
            D::APPLIED,
            "network: with the CAs added to this machine · for a certificate error: \
             heph inspect network //p:t --check <host>",
        ),
        (D::RUNNER_UNANSWERED, "because of its runner"),
        (D::DISCOVERY_FAILED, "because heph could not prepare them"),
        (D::OFF, "because HEPH_ADDED_CAS is `off`"),
    ] {
        rec.network = Some(D::new(state));
        for text in shown(&rec) {
            assert!(text.contains(what), "{state}: {text}");
            let leads = text.matches("heph inspect network //p:t").count();
            assert_eq!(leads, 1, "{state}: {text}");
        }
    }
    for silent in [
        None,
        Some(D::new(D::NOTHING_TO_ADD)),
        Some(D::new("from_the_future")),
    ] {
        rec.network = silent;
        for text in shown(&rec) {
            assert!(!text.contains("network"), "{text}");
        }
    }
}

/// A workspace holding the fixtures' source files, and the fixtures: one
/// per kind of failure a renderer has to explain.
fn fixtures(ws: &Path) -> Vec<FailureRecord> {
    let write = |rel: &str, text: &str| {
        let path = ws.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("source");
    };
    write("p/BUILD", P_BUILD);
    write("d/BUILD", "x = 1\n\n\ntarget(srcs = srcs)\n");
    write(
        "c/BUILD",
        "\n\n\n\n\ntarget(\n    deps = [\"//d:missing\"],\n)\n",
    );

    let exec = FailedIn::Exec;
    let ran = FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        failed_in: exec,
        path: vec!["//a:root".into(), "//p:t".into()],
        log: Some(slot(
            &ws.join("slots/run"),
            Some("f1"),
            Some("f1"),
            "compiling\nerror: boom\n",
        )),
        left_behind: Some(LeftBehindData {
            log_readable: Some(true),
            ..LeftBehindData::default()
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, "exit status 1"))
    };
    let file = FailureRecord {
        addr: None,
        file: Some("d/BUILD".into()),
        entry: "//d:t".into(),
        path: vec![
            "//a:root".into(),
            "//b:x".into(),
            "//c:y".into(),
            "//d:t".into(),
        ],
        ..FailureRecord::new(
            Diagnostic::new(Stage::Eval, "Variable `srcs` not found")
                .with_location(loc("d/BUILD", 4, 15))
                .with_snippet("target(srcs = srcs)"),
        )
    };
    let missing = FailureRecord {
        path: vec!["//a:root".into(), "//b:x".into(), "//c:y".into()],
        ..target(
            "//c:y",
            Diagnostic::new(
                Stage::Link,
                "depends on //d:missing, which no provider defines",
            )
            .with_location(loc("c/BUILD", 7, 13))
            .with_hint(Hint::new(HintKind::DidYouMean, "//d:mising")),
        )
    };
    let option = target(
        "//p:t",
        Diagnostic::new(Stage::Parse, "unknown option `dep` for driver exec")
            .with_location(loc("p/BUILD", 4, 5))
            .with_hint(Hint::new(HintKind::DidYouMean, "deps"))
            .with_hint(Hint::new(
                HintKind::ValidValues,
                "valid options: deps, tools",
            )),
    );
    let timeout = FailureRecord {
        timed_out: Some(TimedOutData {
            timeout_ms: 10_000,
            abandoned: false,
        }),
        failed_in: exec,
        ..target("//p:slow", Diagnostic::new(Stage::Run, "timed out"))
    };
    vec![ran, file, missing, option, timeout]
}

/// Every fixture says the same facts in both text modes and in `--json`:
/// - what: the culprit and its location;
/// - why: the message or status;
/// - where: the path;
/// - what now: the hints;
/// - the agent's fields: stage and log.
///
/// An absent fact is an explicit `null` in the JSON.
#[test]
fn golden_facts_equal_across_renderers() {
    let ws = tempfile::tempdir().expect("ws");
    for rec in fixtures(ws.path()) {
        let json = serde_json::to_value(json_facts(&rec)).expect("json");
        let d = &rec.diagnostic;
        // The agent's fields, each present.
        assert_eq!(json["stage"], d.stage.as_str(), "{rec:?}");
        for key in ["location", "hints", "truncated", "log_replaced", "streamed"] {
            assert!(json.get(key).is_some(), "{key} missing: {json}");
        }
        assert_eq!(
            json["location"],
            serde_json::to_value(&d.location).expect("loc"),
            "null when absent"
        );
        assert_eq!(
            json["hints"],
            serde_json::to_value(&d.hints).expect("hints")
        );
        assert_eq!(json["log_replaced"], false);

        let boxes: Vec<String> = MODES
            .iter()
            .map(|m| render_box(&rec, &ctx(ws.path(), *m)))
            .collect();
        for b in &boxes {
            // What.
            let name = rec.addr.as_deref().or(rec.file.as_deref()).expect("name");
            let header = b.lines().next().expect("header");
            assert!(header.starts_with(&format!("✗ {name}")), "{b}");
            if let Some(l) = &d.location {
                assert!(
                    b.contains(&format!("╭─[{l}]")),
                    "the location frames its excerpt: {b}"
                );
            }
            // Why.
            match status(&rec) {
                Some(s) => assert!(header.contains(&s), "{b}"),
                None => assert!(b.contains(&d.message), "{b}"),
            }
            // Where.
            if rec.path.len() > 1 {
                assert!(b.contains("reached by: //a:root"), "{b}");
            }
            if rec.file.is_some() {
                assert!(
                    b.contains("evaluated while looking up //d:t, a dependency of //c:y"),
                    "{b}"
                );
            }
            // What now.
            for h in &d.hints {
                assert!(b.contains(&h.text), "{h:?}: {b}");
            }
            // The log.
            assert_eq!(b.contains("╭─[log · 2 lines]"), rec.log.is_some(), "{b}");
        }
        // Both text modes say the same up to what they may name of heph's
        // home; these fixtures leave nothing there.
        assert_eq!(boxes[0], boxes[1], "{rec:?}");
    }
}

/// In both text modes, an unknown option's box frames the source line. It
/// puts the marker under the kwarg, the near-miss at the marker's end, and
/// the valid options after the frame.
#[test]
fn unknown_option_framed_box_marker_under_kwarg() {
    let ws = tempfile::tempdir().expect("ws");
    let rec = fixtures(ws.path()).swap_remove(3);
    for mode in MODES {
        assert_eq!(
            render_box(&rec, &ctx(ws.path(), mode)),
            "✗ //p:t\n\
             \x20 unknown option `dep` for driver exec\n\
             \x20   ╭─[p/BUILD:4:5]\n\
             \x20 4 │     dep = [],\n\
             \x20   │     ─┬─\n\
             \x20   │      ╰── did you mean `deps`?\n\
             \x20   ╰────\n\
             \x20 valid options: deps, tools\n",
            "{mode:?}"
        );
    }
}

/// A diagnostic's causes show under its message, one `- ` row each in order,
/// above its excerpt and hints. For a plugin's host-callback failure they
/// are the host's words. This holds in both text modes and on the streamed
/// line: without it, the callback hint's "the cause named above" names
/// nothing. An empty `causes` adds no row.
#[test]
fn a_diagnostics_causes_show_under_it() {
    let ws = tempfile::tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir");
    std::fs::write(ws.path().join("p/BUILD"), P_BUILD).expect("write");
    let d = Diagnostic {
        location: Some(loc("p/BUILD", 3, 5)),
        hints: vec![Hint::new(
            HintKind::Other,
            "the failure is in heph, not in the plugin: fix the cause named above",
        )],
        ..Diagnostic::new(Stage::Spec, "plugin `cb`: host callback `note_dep` failed")
    };
    let rec = FailureRecord {
        causes: vec![
            "host resolving //dep:x".to_owned(),
            "io: refused".to_owned(),
        ],
        ..target("//p:t", d)
    };
    for mode in MODES {
        assert_eq!(
            render_box(&rec, &ctx(ws.path(), mode)),
            "✗ //p:t\n\
             \x20 plugin `cb`: host callback `note_dep` failed\n\
             \x20 - host resolving //dep:x\n\
             \x20 - io: refused\n\
             \x20   ╭─[p/BUILD:3:5]\n\
             \x20 3 │     driver = \"exec\",\n\
             \x20   │     ──────\n\
             \x20   ╰────\n\
             \x20 the failure is in heph, not in the plugin: fix the cause named above\n",
            "{mode:?}"
        );
    }
    assert_eq!(
        streamed_exec_line(&rec, &RenderCtx::default()),
        "✗ //p:t · heph log //p:t\n\
         \x20 plugin `cb`: host callback `note_dep` failed\n\
         \x20 - host resolving //dep:x\n\
         \x20 - io: refused\n\
         \x20 the failure is in heph, not in the plugin: fix the cause named above"
    );
}

/// The causes a record counted rather than kept are said after the kept
/// ones, `+N more`, on the streamed line as in the box.
#[test]
fn counted_causes_are_said_on_the_streamed_line() {
    let rec = FailureRecord {
        causes: vec!["host resolving //dep:x".to_owned()],
        more_causes: 3,
        ..target(
            "//p:t",
            Diagnostic::new(Stage::Spec, "plugin `cb`: host callback failed"),
        )
    };
    assert_eq!(
        streamed_exec_line(&rec, &RenderCtx::default()),
        "✗ //p:t · heph log //p:t\n\
         \x20 plugin `cb`: host callback failed\n\
         \x20 - host resolving //dep:x\n\
         \x20 +3 more"
    );
}

fn marked(rows: &[FrameRow]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut it = rows.iter().peekable();
    while let Some(row) = it.next() {
        if let FrameRow::Source { text, .. } = row {
            let marker = match it.peek() {
                Some(FrameRow::Marker(m)) => m.clone(),
                _ => String::new(),
            };
            out.push((text.clone(), marker));
        }
    }
    out
}

#[test]
fn reframe_tabs_before_kwarg() {
    let rows = reframe(
        Some("target(\n\tdep = [],\n)\n"),
        None,
        &loc("p/BUILD", 2, 2),
        None,
    )
    .expect("framed");
    assert_eq!(
        marked(&rows),
        [("        dep = [],".to_owned(), "        ───".to_owned())]
    );
}

#[test]
fn reframe_span_over_3_lines() {
    let src = "x = f(\n    a,\n    b)\ny = 1\n";
    let snippet = "x = f(\n    a,\n    b)";
    let rows = reframe(Some(src), Some(snippet), &loc("p/BUILD", 1, 5), None).expect("framed");
    assert_eq!(
        marked(&rows),
        [
            ("x = f(".to_owned(), "    ──".to_owned()),
            ("    a,".to_owned(), "    ──".to_owned()),
            ("    b)".to_owned(), "    ──".to_owned()),
        ]
    );
    let numbers: Vec<usize> = rows
        .iter()
        .filter_map(|r| match r {
            FrameRow::Source { line, .. } => Some(*line),
            FrameRow::Marker(_) => None,
        })
        .collect();
    assert_eq!(numbers, [1, 2, 3]);
    // A snippet the file no longer has: the one line at the location.
    let rows =
        reframe(Some(src), Some("other\nlines"), &loc("p/BUILD", 1, 5), None).expect("framed");
    assert_eq!(marked(&rows), [("x = f(".to_owned(), "    ─".to_owned())]);
}

#[test]
fn reframe_crlf() {
    let rows = reframe(
        Some("a\r\n  dep = 1\r\n"),
        None,
        &loc("p/BUILD", 2, 3),
        None,
    )
    .expect("framed");
    assert_eq!(
        marked(&rows),
        [("  dep = 1".to_owned(), "  ───".to_owned())]
    );
}

#[test]
fn reframe_bom() {
    let rows =
        reframe(Some("\u{feff}dep = 1\n"), None, &loc("p/BUILD", 1, 1), None).expect("framed");
    assert_eq!(marked(&rows), [("dep = 1".to_owned(), "───".to_owned())]);
}

#[test]
fn reframe_10k_char_line() {
    let line = format!("{} dep {}", "x".repeat(5000), "y".repeat(5000));
    let rows = reframe(Some(&line), None, &loc("p/BUILD", 1, 5002), None).expect("framed");
    let [(text, marker)] = marked(&rows).try_into().expect("one line");
    assert!(text.chars().count() <= SNIPPET_LINE_CAP, "{}", text.len());
    assert!(text.starts_with('…') && text.ends_with('…'), "{text}");
    let at = marker.find('─').expect("a marker");
    assert_eq!(marker.chars().filter(|&c| c == '─').count(), 3);
    // The marker's column is the span's: `dep` starts there.
    let under: String = text.chars().skip(at).take(3).collect();
    assert_eq!(under, "dep");
}

#[test]
fn reframe_e_acute_before_span() {
    let rows =
        reframe(Some("é = 1; dep = 2\n"), None, &loc("p/BUILD", 1, 8), None).expect("framed");
    assert_eq!(
        marked(&rows),
        [("é = 1; dep = 2".to_owned(), "       ───".to_owned())]
    );
}

#[test]
fn reframe_stale_span() {
    let src = "a = 1\nb = 2\n";
    assert_eq!(reframe(Some(src), None, &loc("p/BUILD", 9, 1), None), None);
    assert_eq!(
        reframe(Some(src), None, &loc("p/BUILD", 1, 40), None),
        None,
        "a column past the line's end"
    );
    // Rendered: `file:line`, no excerpt.
    let ws = tempfile::tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("p")).expect("dir");
    std::fs::write(ws.path().join("p/BUILD"), src).expect("src");
    let rec = target(
        "//p:t",
        Diagnostic::new(Stage::Parse, "bad").with_location(loc("p/BUILD", 9, 1)),
    );
    let b = render_box(&rec, &ctx(ws.path(), RenderMode::Line));
    assert_eq!(b, "✗ //p:t\n  bad\n  at p/BUILD:9\n");
}

#[test]
fn reframe_builtin_source_no_file() {
    assert_eq!(
        reframe(None, Some("def f():"), &loc("x.bzl", 3, 1), None),
        None
    );
    let ws = tempfile::tempdir().expect("ws");
    let rec = target(
        "//p:t",
        Diagnostic::new(Stage::Eval, "bad")
            .with_location(loc("prelude/defs.bzl", 3, 1))
            .with_snippet("def f():"),
    );
    let b = render_box(&rec, &ctx(ws.path(), RenderMode::Report));
    assert!(b.contains("  at prelude/defs.bzl:3\n"), "{b}");
    assert!(!b.contains("╭─["), "{b}");
}

/// A file culprit's location that names its own file, with no line, adds no
/// `at` row: the header names the file. The record holds this as a typed
/// fact, set before the scrub. So no row comes back when the scrub changes
/// the location's file (a needle in the path) and it differs from the
/// culprit's. A location in another file is a row.
#[test]
fn file_only_location_in_the_culprit_file_has_no_at_row() {
    let ws = tempfile::tempdir().expect("ws");
    let file_only = |f: &str| SourceLoc::file_only(f.to_owned()).expect("relative");
    let rec = FailureRecord {
        file: Some("d/hunter2-hunter2/BUILD".to_owned()),
        entry: "//d:t".to_owned(),
        location_is_culprit_file: true,
        ..FailureRecord::new(
            Diagnostic::new(Stage::Eval, "bad").with_location(file_only("d/[redacted]/BUILD")),
        )
    };
    for mode in MODES {
        let b = render_box(&rec, &ctx(ws.path(), mode));
        assert!(!b.contains("  at "), "{b}");
    }

    let mut other = rec.clone();
    other.location_is_culprit_file = false;
    other.diagnostic.location = Some(file_only("d/defs.bzl"));
    for mode in MODES {
        let b = render_box(&other, &ctx(ws.path(), mode));
        assert!(b.contains("  at d/defs.bzl\n"), "{b}");
    }
}

fn widths(rows: &[String]) -> Vec<usize> {
    rows.iter().map(|r| styled_width(r)).collect()
}

#[test]
fn wrap_cjk() {
    let rows = wrap("漢字漢字漢字", 5);
    assert_eq!(rows, ["漢字", "漢字", "漢字"]);
    assert!(widths(&rows).iter().all(|&w| w <= 5));
    assert_eq!(wrap("ab 漢字", 4), ["ab", "漢字"]);
}

#[test]
fn wrap_long_token() {
    assert_eq!(wrap("a abcdefghij", 4), ["a", "abcd", "efgh", "ij"]);
    // Never between a char and its combining mark.
    let rows = wrap("e\u{301}e\u{301}e\u{301}", 2);
    assert_eq!(rows, ["e\u{301}e\u{301}", "e\u{301}"]);
    // Spaces at a break start no row; leading spaces are kept.
    assert_eq!(wrap("  ab cd", 5), ["  ab", "cd"]);
    // An SGR takes no column and is never split.
    assert_eq!(wrap("\x1b[31mabcd\x1b[0m", 2), ["\x1b[31mab", "cd\x1b[0m"]);
}

#[test]
fn wrap_width_1() {
    assert_eq!(wrap("ab 漢", 1), ["a", "b", "漢"]);
    assert_eq!(wrap("ab", 0), ["a", "b"]);
    assert_eq!(wrap("", 1), [""]);
    // A whole box at width 1 renders.
    let ws = tempfile::tempdir().expect("ws");
    for rec in fixtures(ws.path()) {
        let c = RenderCtx {
            width: Some(1),
            ..ctx(ws.path(), RenderMode::Report)
        };
        assert!(!render_box(&rec, &c).is_empty());
    }
}

fn long_failure() -> FailureRecord {
    let msg = format!("{}cause-at-the-end", "word ".repeat(40));
    target("//p:t", Diagnostic::new(Stage::Parse, msg))
}

/// The width is the context's when the box is drawn: a terminal resized
/// between the run and the report wraps the report at the final width.
#[test]
fn wrap_resized_between_run_and_report() {
    let rec = long_failure();
    let draw = |w| {
        render_box(
            &rec,
            &RenderCtx {
                width: Some(w),
                ..RenderCtx::default()
            },
        )
    };
    let (narrow, wide) = (draw(40), draw(100));
    for (b, w) in [(&narrow, 40), (&wide, 100)] {
        assert!(b.lines().all(|l| width(l) <= w), "{w}: {b}");
    }
    assert!(narrow.lines().count() > wide.lines().count());
}

#[test]
fn wrap_cause_at_end_visible() {
    let b = render_box(
        &long_failure(),
        &RenderCtx {
            width: Some(30),
            ..RenderCtx::default()
        },
    );
    assert!(b.contains("cause-at-the-end"), "{b}");
    assert!(b.lines().all(|l| width(l) <= 30), "{b}");
    // A continuation is indented past the row it continues.
    assert!(
        b.lines().nth(2).expect("wrapped").starts_with("    word"),
        "{b}"
    );
}

/// Every fixture's box, in both modes, with colour off and on.
fn every_box(ws: &Path, extra: &[FailureRecord], rel: &WorkspaceRel) -> Vec<String> {
    let mut recs = fixtures(ws);
    recs.extend_from_slice(extra);
    let mut out = Vec::new();
    for rec in &recs {
        for mode in MODES {
            for color in [false, true] {
                let c = RenderCtx {
                    rel: rel.clone(),
                    color,
                    ..ctx(ws, mode)
                };
                out.push(render_box(rec, &c));
            }
        }
    }
    out
}

/// The renderer adds no engine frame to what it was given.
#[test]
fn rendered_messages_have_no_internal_frames() {
    let ws = tempfile::tempdir().expect("ws");
    for b in every_box(ws.path(), &[], &WorkspaceRel::default()) {
        for frame in ["get_def:", "link:", "meta:", "execute", "get spec:"] {
            assert!(!b.contains(frame), "{frame}: {b}");
        }
    }
}

/// Text heph wrote names workspace paths relative: the message, a cause, a
/// hint, the location.
#[test]
fn rendered_messages_have_no_absolute_workspace_paths() {
    let ws = tempfile::tempdir().expect("ws");
    let root = ws.path().to_string_lossy().into_owned();
    let rec = FailureRecord {
        causes: vec![format!("{root}/q/BUILD: bad")],
        ..target(
            "//p:t",
            Diagnostic::new(Stage::Parse, format!("cannot read {root}/p/data.txt"))
                .with_hint(Hint::new(HintKind::Other, format!("see {root}/docs"))),
        )
    };
    let rel = WorkspaceRel::workspace(ws.path());
    for b in every_box(ws.path(), &[rec], &rel) {
        assert!(!b.contains(&format!("{root}/")), "{b}");
    }
    let b = render_box(
        &FailureRecord {
            causes: vec![format!("{root}/q/BUILD: bad")],
            ..target(
                "//p:t",
                Diagnostic::new(Stage::Parse, format!("cannot read {root}/p/data.txt")),
            )
        },
        &RenderCtx {
            rel,
            ..RenderCtx::default()
        },
    );
    assert_eq!(b, "✗ //p:t\n  cannot read p/data.txt\n  - q/BUILD: bad\n");
}

/// Nothing reaches a box through `Debug` (`Int(3)`, `Some(..)`, a struct's
/// braces). A record with every fact set draws only words, and the values in
/// its messages stay in the JSON notation they were written in.
#[test]
fn rendered_values_are_json_notation() {
    use hcore::htvalue::Value;
    let ws = tempfile::tempdir().expect("ws");
    let value = Value::Map(
        [
            ("X".to_owned(), Value::Bool(true)),
            ("Y".to_owned(), Value::Null()),
        ]
        .into(),
    );
    let full = FailureRecord {
        causes: vec![format!(
            "expected 3, got {}",
            Value::List(vec![Value::String("X".into())]).render()
        )],
        more_causes: 2,
        exit: Some(ExitData {
            code: None,
            signal: Some(libc::SIGKILL),
            status: "signal: 9".into(),
        }),
        failed_in: FailedIn::Exec,
        frozen_diff: Some(frozen(&[(DiffOp::Removed, "-a"), (DiffOp::Added, "+b")])),
        left_behind: Some(LeftBehindData {
            sandbox: Some("/h/sandbox/x (kept)".into()),
            log_readable: Some(false),
            ..LeftBehindData::default()
        }),
        ..target(
            "//p:t",
            Diagnostic::new(
                Stage::Run,
                format!("value {} is not a list", value.render()),
            )
            .with_location(loc("p/BUILD", 4, 5))
            .with_hint(Hint::new(HintKind::DeclareTool, "declare the tool")),
        )
    };
    for mode in MODES {
        let b = render_box(&full, &ctx(ws.path(), mode));
        assert!(
            b.contains(r#"value {"X": true, "Y": null} is not a list"#),
            "{b}"
        );
        assert!(b.contains(r#"got ["X"]"#), "{b}");
    }
    for b in every_box(ws.path(), &[full], &WorkspaceRel::default()) {
        for debug in [
            "Int(", "String(", "Error {", "Some(", "None", "True", "Exit", "Stage::", " { ",
        ] {
            assert!(!b.contains(debug), "{debug}: {b}");
        }
    }
}

/// A failure before the run had no log, so its box does not say none was
/// kept. A failure of the process that kept none still says so.
#[test]
fn no_log_line_for_failure_before_run() {
    let left = LeftBehindData {
        log_readable: Some(false),
        ..LeftBehindData::default()
    };
    let before = FailureRecord {
        left_behind: Some(left.clone()),
        ..target("//p:t", Diagnostic::new(Stage::Link, "bad dep"))
    };
    for mode in MODES {
        let b = render_box(
            &before,
            &RenderCtx {
                mode,
                ..RenderCtx::default()
            },
        );
        assert_eq!(b, "✗ //p:t\n  bad dep\n", "{mode:?}");
    }
    let ran = FailureRecord {
        failed_in: FailedIn::Exec,
        ..before
    };
    assert!(render_box(&ran, &RenderCtx::default()).contains("  log: none kept\n"));
}

/// `none kept` says why when the record knows. A run whose outputs
/// are credential material keeps its log in memory only; a log with a path
/// the engine cannot open gives no reason.
#[test]
fn none_kept_says_why_for_credential_material() {
    let material = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(LogRef {
            lines: 1,
            memory_tail: Some("x".into()),
            ..LogRef::default()
        }),
        left_behind: Some(LeftBehindData {
            log_readable: Some(false),
            ..LeftBehindData::default()
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
    };
    for mode in MODES {
        let b = render_box(
            &material,
            &RenderCtx {
                mode,
                ..RenderCtx::default()
            },
        );
        assert!(
            b.ends_with("  log: none kept (credential material)\n"),
            "{mode:?}: {b}"
        );
    }
    let on_disk = FailureRecord {
        log: Some(LogRef {
            path: Some("/nowhere/log.txt".into()),
            ..LogRef::default()
        }),
        ..material
    };
    assert!(
        render_box(&on_disk, &RenderCtx::default()).ends_with("  log: none kept\n"),
        "{}",
        render_box(&on_disk, &RenderCtx::default())
    );
}

/// Both modes show what the culprit took down and the kept `failure_out`
/// groups.
#[test]
fn box_shows_took_down_and_kept_groups_in_both_modes() {
    let group = |name: &str, dir, files| hcore::events::KeptGroup {
        name: name.into(),
        dir,
        files,
    };
    let rec = FailureRecord {
        failed_in: FailedIn::Exec,
        took_down: Some(hcore::events::TookDownData {
            named: vec!["//p:a".into(), "//p:b".into()],
            total: 9,
        }),
        left_behind: Some(LeftBehindData {
            outputs: Some("/h/failures/k/out".into()),
            // A directory says so typed: `a.txt` and `one` read the same
            // but for `dir`, and only `dir` gives `one` its slash and count.
            kept: vec![
                group("a.txt", false, 1),
                group("one", true, 1),
                group("report", true, 3),
            ],
            kept_more: 2,
            ..LeftBehindData::default()
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
    };
    let draw = |mode| {
        render_box(
            &rec,
            &RenderCtx {
                mode,
                ..RenderCtx::default()
            },
        )
    };
    assert_eq!(
        draw(RenderMode::Report),
        "✗ //p:t\n  boom\n  took down: //p:a, //p:b +7 more\n\
         \x20 outputs: a.txt, one/ (1 file), report/ (3 files), +2 more · heph inspect failure //p:t\n"
    );
    assert_eq!(
        draw(RenderMode::Line),
        "✗ //p:t\n  boom\n  took down: //p:a, //p:b +7 more\n\
         \x20 outputs: a.txt, one/ (1 file), report/ (3 files), +2 more · /h/failures/k/out\n"
    );
}

/// Report mode names no path into heph's home; line mode names the slot's.
#[test]
fn report_mode_names_commands_not_slot_paths() {
    let rec = FailureRecord {
        failed_in: FailedIn::Exec,
        left_behind: Some(LeftBehindData {
            log_path: Some("/h/failures/k/log.txt".into()),
            outputs: Some("/h/failures/k/out".into()),
            log_readable: Some(true),
            ..LeftBehindData::default()
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
    };
    let draw = |mode| {
        render_box(
            &rec,
            &RenderCtx {
                mode,
                ..RenderCtx::default()
            },
        )
    };
    assert_eq!(
        draw(RenderMode::Line),
        "✗ //p:t\n  boom\n  full log: /h/failures/k/log.txt\n  outputs: /h/failures/k/out\n  \
         log: heph log //p:t\n"
    );
    assert_eq!(
        draw(RenderMode::Report),
        "✗ //p:t\n  boom\n  outputs: kept · heph inspect failure //p:t\n  log: heph log //p:t\n"
    );
}

/// The log as `open_tail` finds it: this failure's, streamed (the pointer),
/// replaced by a newer failed run, cleared, or an older heph's slot read
/// with no claim. `--json` says replaced only when it was.
#[test]
fn log_rows_follow_the_slot() {
    let ws = tempfile::tempdir().expect("ws");
    let with = |log: LogRef, streamed: bool| FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(log),
        streamed,
        ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
    };
    let draw = |rec: &FailureRecord| render_box(rec, &RenderCtx::default());

    let own = with(
        slot(&ws.path().join("a"), Some("f1"), Some("f1"), "x\ny\n"),
        false,
    );
    assert_eq!(
        draw(&own),
        "✗ //p:t\n  boom\n    ╭─[log · 2 lines]\n  1 │ x\n  2 │ y\n    ╰────\n"
    );
    assert!(!json_facts(&own).log_replaced);

    let lines: String = (1..=5).map(|i| format!("l{i}\n")).collect();
    let short = RenderCtx {
        log_lines: 2,
        ..RenderCtx::default()
    };
    let cut = with(
        slot(&ws.path().join("cut"), Some("f1"), Some("f1"), &lines),
        false,
    );
    assert_eq!(
        render_box(&cut, &short),
        "✗ //p:t\n  boom\n    ╭─[log · 5 lines]\n    │ … 3 earlier lines\n  4 │ l4\n  \
         5 │ l5\n    ╰────\n"
    );

    let streamed = with(
        slot(&ws.path().join("b"), Some("f1"), Some("f1"), "x\ny\n"),
        true,
    );
    assert_eq!(
        draw(&streamed),
        "✗ //p:t\n  boom\n  (output not shown here: 2 lines · heph log //p:t)\n"
    );
    assert!(json_facts(&streamed).streamed);

    let empty = with(
        slot(&ws.path().join("e"), Some("f1"), Some("f1"), ""),
        false,
    );
    // A log of 0 bytes: nothing about it, not even that it is empty.
    assert_eq!(draw(&empty), "✗ //p:t\n  boom\n");

    let replaced = with(
        slot(&ws.path().join("c"), Some("f2"), Some("f1"), "x\n"),
        false,
    );
    assert_eq!(
        draw(&replaced),
        "✗ //p:t\n  boom\n  log replaced by a newer failed run: heph log //p:t\n"
    );
    assert!(json_facts(&replaced).log_replaced);

    let mut gone = slot(&ws.path().join("d"), Some("f1"), Some("f1"), "x\n");
    gone.path = Some(ws.path().join("nowhere/log.txt").display().to_string());
    let cleared = with(gone, false);
    assert_eq!(
        draw(&cleared),
        "✗ //p:t\n  boom\n  log cleared (a later run, gc or clean removed it); re-run to \
         regenerate\n"
    );
    assert!(!json_facts(&cleared).log_replaced);

    let older = with(slot(&ws.path().join("o"), None, None, "x\n"), false);
    assert_eq!(
        draw(&older),
        "✗ //p:t\n  boom\n    ╭─[log · 1 line]\n  1 │ x\n    ╰────\n"
    );

    let memory = with(
        LogRef {
            lines: 10,
            memory_tail: Some("i\nj".into()),
            ..LogRef::default()
        },
        false,
    );
    assert_eq!(
        draw(&memory),
        "✗ //p:t\n  boom\n     ╭─[log · 10 lines]\n     │ … 8 earlier lines\n   9 │ i\n  \
         10 │ j\n     ╰────\n"
    );

    // A streamed target whose log `heph log` cannot open shows its tail, not
    // a pointer with no command. Two cases: the memory tail of a log kept
    // nowhere, and a slot's log the engine says cannot be read.
    let streamed_memory = with(
        LogRef {
            lines: 10,
            memory_tail: Some("i\nj".into()),
            ..LogRef::default()
        },
        true,
    );
    assert_eq!(draw(&streamed_memory), draw(&memory));
    let mut streamed_unreadable = with(
        slot(&ws.path().join("u"), Some("f1"), Some("f1"), "x\ny\n"),
        true,
    );
    streamed_unreadable.left_behind = Some(LeftBehindData {
        log_readable: Some(false),
        ..LeftBehindData::default()
    });
    let drawn = draw(&streamed_unreadable);
    assert!(
        drawn.contains("  1 │ x\n  2 │ y\n") && !drawn.contains("output not shown here"),
        "{drawn}"
    );
}

/// A log line's controls are escaped, never sent; heph's home is redacted
/// from it, its workspace paths kept.
#[test]
fn log_lines_escaped_and_home_redacted() {
    let ws = tempfile::tempdir().expect("ws");
    let rec = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(slot(
            &ws.path().join("a"),
            Some("f"),
            Some("f"),
            "\x1b[?1049h /h/.heph/x /ws/a\n",
        )),
        ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
    };
    let c = RenderCtx {
        redact: Redact::of([PathBuf::from("/h/.heph")]),
        rel: WorkspaceRel::of([PathBuf::from("/ws")]),
        ..RenderCtx::default()
    };
    let b = render_box(&rec, &c);
    assert!(b.contains("1 │ \\x1b[?1049h <heph home>/x /ws/a\n"), "{b}");
}

#[test]
/// A driver's own diagnostic beside an exit is shown by the box, the
/// report's overflow line and the streamed line, hints too. A message that
/// only says how the process ended (compact's `process_end_message`) is not
/// repeated under a header that says it.
fn raised_diagnostic_with_exit_is_shown() {
    let exit = |rec: FailureRecord| FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        failed_in: FailedIn::Exec,
        ..rec
    };
    let raised = exit(target(
        "//p:vet",
        Diagnostic::new(Stage::Run, "go vet found 2 issues")
            .with_hint(Hint::new(HintKind::Other, "run go vet ./... locally")),
    ));
    let ctx = RenderCtx::default();
    let b = render_box(&raised, &ctx);
    assert!(b.starts_with("✗ //p:vet · exit status 1\n"), "{b}");
    assert!(b.contains("go vet found 2 issues"), "{b}");
    assert!(b.contains("run go vet ./... locally"), "{b}");
    assert_eq!(
        one_line(&raised, &ctx),
        "✗ //p:vet · exit status 1 · go vet found 2 issues"
    );
    assert_eq!(
        streamed_exec_line(&raised, &ctx),
        "✗ //p:vet · exit status 1 · heph log //p:vet\n  \
         go vet found 2 issues\n  \
         run go vet ./... locally"
    );

    // Only the header says it: no row, no second line. Compact marks this
    // with a typed field (`message_is_end`), never by the message's words.
    let status_only = FailureRecord {
        message_is_end: true,
        ..exit(target(
            "//p:t",
            Diagnostic::new(Stage::Run, "exit status 1"),
        ))
    };
    let b = render_box(&status_only, &ctx);
    assert_eq!(b.matches("exit status 1").count(), 1, "{b}");
    assert_eq!(one_line(&status_only, &ctx), "✗ //p:t · exit status 1");
    assert_eq!(
        streamed_exec_line(&status_only, &ctx),
        "✗ //p:t · exit status 1 · heph log //p:t"
    );

    // A remedy kept beside the exit frame is shown without the
    // `: exit status 1` the header already says. Compact carries the
    // remedy's words apart (`message_without_end`), so nothing is cut from
    // the message's text.
    let remedy = FailureRecord {
        message_without_end: Some("select a builder with `builder = \"heph\"`".into()),
        ..exit(target(
            "//app:img",
            Diagnostic::new(
                Stage::Run,
                "select a builder with `builder = \"heph\"`: exit status 1",
            ),
        ))
    };
    let b = render_box(&remedy, &ctx);
    assert_eq!(b.matches("exit status 1").count(), 1, "{b}");
    assert!(
        b.contains("select a builder with `builder = \"heph\"`"),
        "{b}"
    );
    assert_eq!(
        one_line(&remedy, &ctx),
        "✗ //app:img · exit status 1 · select a builder with `builder = \"heph\"`"
    );
    assert_eq!(
        streamed_exec_line(&remedy, &ctx),
        "✗ //app:img · exit status 1 · heph log //app:img\n  \
         select a builder with `builder = \"heph\"`"
    );
    // The record keeps the whole message, for `--json`.
    assert!(remedy.diagnostic.message.ends_with(": exit status 1"));

    // A message that reads as the status, with neither typed field set (a
    // cdylib's own text, a driver's diagnostic), is the driver's words. It
    // is shown whole: the box compares no text.
    let plugin_words = exit(target(
        "//p:cd",
        Diagnostic::new(Stage::Run, "build failed: exit status 1"),
    ));
    let b = render_box(&plugin_words, &ctx);
    assert!(b.contains("\n  build failed: exit status 1\n"), "{b}");
    assert_eq!(
        one_line(&plugin_words, &ctx),
        "✗ //p:cd · exit status 1 · build failed: exit status 1"
    );
}

#[test]
/// The streamed line words paths as the box does: heph's home redacted, the
/// workspace's paths relative to it.
fn streamed_line_redacts_home_and_relativizes_workspace() {
    let home = tempfile::tempdir().expect("home");
    let ws = tempfile::tempdir().expect("ws");
    let ctx = RenderCtx {
        redact: Redact::heph_home(home.path()),
        rel: WorkspaceRel::workspace(ws.path()),
        ..RenderCtx::default()
    };
    let rec = FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        failed_in: FailedIn::Exec,
        ..target(
            "//p:t",
            Diagnostic::new(
                Stage::Run,
                format!(
                    "{}/sandbox/x/run.sh failed on {}/a/x.go",
                    home.path().display(),
                    ws.path().display()
                ),
            ),
        )
    };
    let line = streamed_exec_line(&rec, &ctx);
    let boxed = render_box(&rec, &ctx);
    for needle in [
        home.path().display().to_string(),
        ws.path().display().to_string(),
    ] {
        assert!(!line.contains(&needle), "{needle} in {line}");
    }
    assert!(line.contains(" a/x.go"), "{line}");
    let shown = line.lines().nth(1).expect("the message line").trim();
    assert!(
        boxed.contains(shown),
        "{shown:?} not as the box words it:\n{boxed}"
    );
}

#[test]
fn header_names_exit_signal_timeout_and_diff() {
    let with = |f: fn(&mut FailureRecord)| {
        let mut rec = target("//p:t", Diagnostic::new(Stage::Run, "m"));
        f(&mut rec);
        render_box(&rec, &RenderCtx::default())
            .lines()
            .next()
            .expect("header")
            .to_owned()
    };
    assert_eq!(
        with(|r| {
            r.exit = Some(ExitData {
                code: Some(3),
                signal: None,
                status: String::new(),
            })
        }),
        "✗ //p:t · exit status 3"
    );
    assert_eq!(
        with(|r| {
            r.exit = Some(ExitData {
                code: None,
                signal: Some(libc::SIGKILL),
                status: String::new(),
            })
        }),
        format!("✗ //p:t · killed by signal {} (SIGKILL)", libc::SIGKILL)
    );
    assert_eq!(
        with(|r| {
            r.timed_out = Some(TimedOutData {
                timeout_ms: 90_000,
                abandoned: true,
            })
        }),
        "✗ //p:t · timed out after 1m30s (its timeout)"
    );
    // Abandoned, the box says so on its own row, right under the message.
    let abandoned = FailureRecord {
        timed_out: Some(TimedOutData {
            timeout_ms: 90_000,
            abandoned: true,
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, "m"))
    };
    assert_eq!(
        render_box(&abandoned, &RenderCtx::default()),
        format!(
            "✗ //p:t · timed out after 1m30s (its timeout)\n  m\n  {}\n",
            hcore::failure::ABANDONED
        )
    );
    assert_eq!(
        with(|r| r.frozen_diff = Some(frozen(&[(DiffOp::Added, "+b")]))),
        "✗ //p:t · generated output differs from tree"
    );
    let file = FailureRecord {
        addr: None,
        file: Some("d/BUILD".into()),
        ..FailureRecord::new(Diagnostic::new(Stage::Eval, "m"))
    };
    assert_eq!(render_box(&file, &RenderCtx::default()), "✗ d/BUILD\n  m\n");
}

/// Of 80 failures the first 50 get a box and the other 30 a line each. Then
/// come the count and the command that reads the rest.
#[test]
fn tui_report_80_failures_50_boxes_30_lines() {
    let recs: Vec<FailureRecord> = (0..80)
        .map(|i| target(&format!("//p:t{i}"), Diagnostic::new(Stage::Run, "boom")))
        .collect();
    let out = render_report(&recs, &RenderCtx::default());
    let lines: Vec<&str> = out.lines().collect();
    let boxes = lines
        .iter()
        .filter(|l| l.starts_with("✗ ") && !l.contains(" · "))
        .count();
    let short: Vec<&&str> = lines
        .iter()
        .filter(|l| l.starts_with("✗ ") && l.contains(" · "))
        .collect();
    assert_eq!(boxes, BOX_CAP);
    assert_eq!(short.len(), 30);
    assert_eq!(*short[0], "✗ //p:t50 · boom");
    assert_eq!(
        lines.last(),
        Some(&"30 more: heph inspect failure --json <addr>")
    );
    assert_eq!(lines.iter().filter(|l| **l == "  boom").count(), BOX_CAP);
    // Under the cap: boxes only.
    let out = render_report(&recs[..3], &RenderCtx::default());
    assert_eq!(
        out,
        "✗ //p:t0\n  boom\n\n✗ //p:t1\n  boom\n\n✗ //p:t2\n  boom\n"
    );
}

#[test]
fn totals_skipped_fail_fast_and_streamed_lines() {
    assert_eq!(
        totals_line(&["//c:y", "d/BUILD"], 3),
        "2 failed: //c:y, d/BUILD · 3 skipped"
    );
    assert_eq!(
        totals_line(&["a", "b", "c", "d", "e", "f", "g"], 0),
        "7 failed: a, b, c, d, e +2 more (heph inspect failure --json <addr>)"
    );
    // Bounded whatever the culprits' names and count.
    let long = "x".repeat(10_000);
    let many = vec![long.as_str(); 10_000];
    let line = totals_line(&many, 3);
    assert!(
        line.len() < TOTALS_NAMED * (TOTALS_NAME_MAX + 8) + 120,
        "{}",
        line.len()
    );
    assert!(
        line.starts_with("10,000 failed: ")
            && line.ends_with(" +9,995 more (heph inspect failure --json <addr>) · 3 skipped"),
        "{line}"
    );
    assert_eq!(totals_line::<&str>(&[], 1), "1 skipped");
    assert_eq!(totals_line::<&str>(&[], 0), "");
    assert_eq!(
        skipped_line("//a:root", "//c:y"),
        "– //a:root skipped: //c:y failed"
    );
    assert_eq!(
        fail_fast_lines(&["//p:slow"], 2),
        "stopped by --fail-fast: //p:slow (was running)\n\
         stopped by --fail-fast: 2 queued targets never started\n"
    );
    assert_eq!(fail_fast_lines::<&str>(&[], 0), "");
    let rec = FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        // As compact records a process failure with no diagnostic.
        message_is_end: true,
        ..target("//p:a b", Diagnostic::new(Stage::Run, "exit status 1"))
    };
    assert_eq!(
        streamed_exec_line(&rec, &RenderCtx::default()),
        "✗ //p:a b · exit status 1 · heph log '//p:a b'"
    );
    let painted = streamed_exec_line(
        &rec,
        &RenderCtx {
            color: true,
            ..RenderCtx::default()
        },
    );
    assert!(
        painted.contains("\x1b[") && painted.contains("heph log '//p:a b'"),
        "{painted:?}"
    );
}

/// `s` with every SGR sequence removed, line by line.
fn strip_sgr(s: &str) -> String {
    s.split_inclusive('\n')
        .map(|l| {
            let (line, nl) = l.strip_suffix('\n').map_or((l, ""), |s| (s, "\n"));
            format!("{}{nl}", clean_inline(line))
        })
        .collect()
}

/// The box's tones, with colour:
/// - the header's mark and name are red bold, its `·` dim;
/// - a frame's border and bar are white, its line numbers dim;
/// - an excerpt's markers are red;
/// - a diff's additions are green, its deletions red, its headers and
///   context plain;
/// - a log tail keeps the target's own SGR colours.
///
/// Without colour there is no escape at all: a target's SGR is shown escaped
/// like every other control. Apart from a log's SGRs, the coloured box is
/// the plain one painted.
#[test]
fn box_tones_and_target_colours_only_with_colour() {
    use crossterm::style::Stylize;
    let ws = tempfile::tempdir().expect("ws");
    let diff = FailureRecord {
        frozen_diff: Some(FrozenDiff {
            truncated: true,
            ..frozen(&[
                (DiffOp::Header, "--- a/x"),
                (DiffOp::Header, "+++ b/x"),
                (DiffOp::Header, "@@ -1,3 +1,3 @@"),
                (DiffOp::Removed, "-gone"),
                (DiffOp::Added, "+added"),
                // A removed `-- x` and an added `++ y` read like file
                // headers; their op says what they are.
                (DiffOp::Removed, "--- x"),
                (DiffOp::Added, "+++ y"),
                (DiffOp::Context, " context"),
                (DiffOp::Note, "\\ No newline at end of file"),
            ])
        }),
        ..target("//p:gen", Diagnostic::new(Stage::Run, "differs"))
    };
    let sgr_log = FailureRecord {
        log: Some(slot(
            &ws.path().join("slots/sgr"),
            Some("f2"),
            Some("f2"),
            "\x1b[31merror: bad\x1b[0m\n\x1b[2Jcleared \u{9b}31mz\nplain\n",
        )),
        failed_in: FailedIn::Exec,
        ..target("//p:sgr", Diagnostic::new(Stage::Run, "exit status 1"))
    };
    let recs = fixtures(ws.path());
    let paint = |rec: &FailureRecord, mode, color| {
        render_box(
            rec,
            &RenderCtx {
                color,
                ..ctx(ws.path(), mode)
            },
        )
    };
    for rec in recs.iter().chain([&diff]) {
        for mode in MODES {
            let plain = paint(rec, mode, false);
            let colored = paint(rec, mode, true);
            assert!(!plain.contains('\x1b'), "{plain:?}");
            assert!(colored.contains('\x1b'), "{colored:?}");
            assert_eq!(strip_sgr(&colored), plain);
        }
    }

    let white_bar = "│".white().to_string();
    let [ran, _, _, option, _] = recs.as_slice() else {
        panic!("five fixtures");
    };
    let b = paint(ran, RenderMode::Report, true);
    let head = format!("{}{}exit status 1\n", "✗ //p:t".red().bold(), " · ".dim());
    assert!(b.starts_with(&head), "{b:?}");
    assert!(
        b.contains(&format!("  {}\n", "╭─[log · 2 lines]".white())),
        "{b:?}"
    );
    assert!(
        b.contains(&format!("  {} {white_bar} compiling\n", "1".dim())),
        "{b:?}"
    );
    assert!(b.contains(&format!("  {}\n", "╰────".white())), "{b:?}");

    let plain = paint(option, RenderMode::Report, false);
    let b = paint(option, RenderMode::Report, true);
    assert!(
        b.contains(&format!("{}\n", "╭─[p/BUILD:4:5]".white())),
        "{b:?}"
    );
    assert!(
        b.contains(&format!("{} {white_bar}     dep = [],\n", "4".dim())),
        "{b:?}"
    );
    let markers: Vec<&str> = plain
        .lines()
        .filter(|l| l.contains('┬') || l.contains("╰──"))
        .filter_map(|l| l.split_once("│ ").map(|(_, m)| m))
        .collect();
    assert_eq!(markers.len(), 2, "{plain}");
    for m in markers {
        assert!(
            b.contains(&format!("{white_bar} {}\n", m.red())),
            "{m}: {b:?}"
        );
    }

    // A culprit's took-down and `log:` rows are heph's plain text and get no
    // colour: the coloured box is the plain one byte for byte.
    let took = FailureRecord {
        took_down: Some(hcore::events::TookDownData {
            named: vec!["//p:u".to_owned()],
            total: 1,
        }),
        ..ran.clone()
    };
    let plain = paint(&took, RenderMode::Report, false);
    let b = paint(&took, RenderMode::Report, true);
    assert!(b.contains("\n  took down: //p:u\n"), "{b:?}");
    assert!(b.ends_with("\n  log: heph log //p:t\n"), "{b:?}");
    assert_eq!(strip_sgr(&b), plain);

    let b = paint(&diff, RenderMode::Report, true);
    assert!(b.contains(&format!("  {}\n", "╭─[diff]".white())), "{b:?}");
    assert!(b.contains(&format!("  {}\n", "╰────".white())), "{b:?}");
    for (line, styled) in [
        ("--- a/x", "--- a/x".to_owned()),
        ("+++ b/x", "+++ b/x".to_owned()),
        ("@@", "@@ -1,3 +1,3 @@".to_owned()),
        ("-gone", "-gone".red().to_string()),
        ("+added", "+added".green().to_string()),
        ("--- x", "--- x".red().to_string()),
        ("+++ y", "+++ y".green().to_string()),
        (" context", " context".to_owned()),
        ("note", "\\ No newline at end of file".to_owned()),
        ("cut", ELLIPSIS.to_owned()),
    ] {
        assert!(
            b.contains(&format!("  {white_bar} {styled}\n")),
            "{line}: {b:?}"
        );
    }

    let plain = paint(&sgr_log, RenderMode::Report, false);
    let b = paint(&sgr_log, RenderMode::Report, true);
    assert!(!plain.contains('\x1b'), "{plain:?}");
    assert!(
        plain.contains("│ \\x1b[31merror: bad\\x1b[0m\n"),
        "{plain:?}"
    );
    assert!(b.contains("\x1b[31merror: bad\x1b[0m"), "{b:?}");
    let shown = "\\x1b[2Jcleared \\u{9b}31mz";
    assert!(plain.contains(&format!("│ {shown}\n")), "{plain:?}");
    assert!(b.contains(&format!("{white_bar} {shown}")), "{b:?}");
    assert!(
        b.contains(&format!("  {} {white_bar} plain\n", "3".dim())),
        "{b:?}"
    );
    // No escape but SGRs: each ESC opens an `ESC [ digits/; m`.
    for (i, _) in b.match_indices('\x1b') {
        let rest = b.get(i + 1..).unwrap_or("");
        let end = rest.find('m').expect("an SGR ends with m");
        let params = rest.get(1..end).unwrap_or("");
        assert!(
            rest.starts_with('[') && params.chars().all(|c| c.is_ascii_digit() || c == ';'),
            "{rest:?}"
        );
    }
    assert!(!b.contains('\u{9b}'), "{b:?}");

    // In colour, heph's home in a log line is redacted and the line keeps
    // its colours. A line longer than the width wraps, with each SGR whole
    // and taking no column.
    let home = tempfile::tempdir().expect("home");
    let h = home.path().display().to_string();
    let w = |n: usize| "w".repeat(n);
    let lines = FailureRecord {
        log: Some(slot(
            &ws.path().join("slots/home"),
            Some("f3"),
            Some("f3"),
            &format!("\x1b[1m{h}\x1b[0m/sandbox/x\n\x1b[33m{}\x1b[0m\n", w(80)),
        )),
        failed_in: FailedIn::Exec,
        ..target("//p:sgr", Diagnostic::new(Stage::Run, "exit status 1"))
    };
    let b = render_box(
        &lines,
        &RenderCtx {
            color: true,
            width: Some(40),
            redact: Redact::heph_home(home.path()),
            ..RenderCtx::default()
        },
    );
    let bar = format!("    {white_bar} ");
    assert!(
        b.contains(&format!(
            "  {} {white_bar} \x1b[1m<heph home>\x1b[0m/sandbox/x\x1b[0m\n\
             \x20 {} {white_bar} \x1b[33m{}\n\
             {bar}{}\n\
             {bar}{}\x1b[0m\x1b[0m\n",
            "1".dim(),
            "2".dim(),
            w(34),
            w(34),
            w(12),
        )),
        "{b:?}"
    );
    assert!(!b.contains(&h), "{b:?}");
    for row in b.lines() {
        assert!(width(&clean_inline(row)) <= 40, "{row:?}");
    }
}

/// A bidi override or isolate in a source excerpt, or in the near-miss
/// label under it, is shown escaped, never drawn. Without this, the box
/// could show the line reordered.
#[test]
fn excerpt_escapes_bidi_controls() {
    let ws = tempfile::tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("p")).expect("dir");
    std::fs::write(
        ws.path().join("p/BUILD"),
        "target(\n    name = \"t\u{202e}x\u{2066}y\",\n)\n",
    )
    .expect("source");
    let rec = target(
        "//p:t",
        Diagnostic::new(Stage::Parse, "bad name")
            .with_location(loc("p/BUILD", 2, 5))
            .with_hint(Hint::new(HintKind::DidYouMean, "na\u{202e}me")),
    );
    for mode in MODES {
        for color in [false, true] {
            let b = render_box(
                &rec,
                &RenderCtx {
                    color,
                    ..ctx(ws.path(), mode)
                },
            );
            assert!(b.contains("╭─[p/BUILD:2:5]"), "{b}");
            assert!(b.contains("name = \"t\\u{202e}x\\u{2066}y\","), "{b}");
            assert!(b.contains("did you mean `na\\u{202e}me`?"), "{b}");
            // With colour, the box's own SGRs are its only controls.
            assert!(
                !b.chars()
                    .any(|c| c != '\x1b' && hcore::diagnostic::is_terminal_control(c)),
                "{b:?}"
            );
        }
    }
}

/// A culprit's box holds what it took down (`+N more` past the names), then
/// its log tail, whole when shorter than the cap, then how to read the whole
/// log. A second culprit that ran no process has its own box, with its
/// message only.
#[test]
fn box_groups_took_down_tail_and_log_row_per_culprit() {
    let ws = tempfile::tempdir().expect("ws");
    let short = FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        message_is_end: true,
        failed_in: FailedIn::Exec,
        took_down: Some(hcore::events::TookDownData {
            named: ["//a:1", "//a:2", "//a:3", "//a:4", "//a:5"]
                .map(str::to_owned)
                .to_vec(),
            total: 7,
        }),
        log: Some(slot(
            &ws.path().join("short"),
            Some("f"),
            Some("f"),
            "only line\n",
        )),
        left_behind: Some(LeftBehindData {
            log_readable: Some(true),
            ..LeftBehindData::default()
        }),
        ..target("//p:short", Diagnostic::new(Stage::Run, "exit status 1"))
    };
    let second = target(
        "//web:gen",
        Diagnostic::new(Stage::Run, "permission denied"),
    );
    let c = RenderCtx {
        log_lines: 3,
        mode: RenderMode::Report,
        ..RenderCtx::default()
    };
    assert_eq!(
        render_box(&short, &c),
        "✗ //p:short · exit status 1\
         \n  took down: //a:1, //a:2, //a:3, //a:4, //a:5 +2 more\
         \n    ╭─[log · 1 line]\
         \n  1 │ only line\
         \n    ╰────\
         \n  log: heph log //p:short\
         \n"
    );
    assert_eq!(
        render_box(&second, &c),
        "✗ //web:gen\n  permission denied\n"
    );
}

/// heph's home is redacted from heph's message and from each log line. A
/// sandbox removed by default gets no row. The one home path a report shows
/// is the sandbox the user asked to keep.
#[test]
fn box_redacts_home_and_names_only_the_kept_sandbox() {
    let home = tempfile::tempdir().expect("home");
    let ws = tempfile::tempdir().expect("ws");
    let h = home.path().display().to_string();
    let removed = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(slot(
            &ws.path().join("a"),
            Some("f"),
            Some("f"),
            &format!("error: {h}/sandbox/p/t/src/main.rs:3: bad\n"),
        )),
        ..target(
            "//p:t",
            Diagnostic::new(Stage::Run, format!("staging {h}/sandbox/ab/in: denied")),
        )
    };
    let c = RenderCtx {
        redact: Redact::heph_home(home.path()),
        mode: RenderMode::Report,
        ..RenderCtx::default()
    };
    assert_eq!(
        render_box(&removed, &c),
        "✗ //p:t\
         \n  staging <heph home>/sandbox/ab/in: denied\
         \n    ╭─[log · 1 line]\
         \n  1 │ error: <heph home>/sandbox/p/t/src/main.rs:3: bad\
         \n    ╰────\
         \n"
    );

    let kept_at = format!("{h}/sandbox/p/__target_t");
    let kept = FailureRecord {
        left_behind: Some(LeftBehindData {
            sandbox: Some(format!("{kept_at} (kept)")),
            ..LeftBehindData::default()
        }),
        ..removed
    };
    let b = render_box(&kept, &c);
    assert!(
        b.ends_with(&format!("\n  sandbox: {kept_at} (kept)\n")),
        "{b}"
    );
    assert_eq!(b.matches(&h).count(), 1, "{b}");
}

/// In both modes, the message names workspace paths relative, through a
/// symlinked root too, and escapes control bytes. The log line keeps the
/// path the tool printed. With no workspace, no path is rewritten.
#[test]
fn box_message_relative_log_line_as_printed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let real = tmp.path().join("real");
    std::fs::create_dir_all(real.join("a")).expect("mkdir");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    let real = std::fs::canonicalize(&real).expect("canonical");
    let file = real.join("a/BUILD").display().to_string();
    let rec = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(slot(
            &tmp.path().join("slot"),
            Some("f"),
            Some("f"),
            &format!("{file}:1: tool said so\n"),
        )),
        ..target(
            "//p:t",
            Diagnostic::new(Stage::Run, format!("reading {file}: denied\x1b[2J")),
        )
    };
    let rows = |rel: WorkspaceRel, mode| {
        render_box(
            &rec,
            &RenderCtx {
                rel,
                mode,
                ..RenderCtx::default()
            },
        )
    };
    for mode in MODES {
        for root in [real.as_path(), link.as_path()] {
            assert_eq!(
                rows(WorkspaceRel::workspace(root), mode),
                format!(
                    "✗ //p:t\
                     \n  reading a/BUILD: denied\\x1b[2J\
                     \n    ╭─[log · 1 line]\
                     \n  1 │ {file}:1: tool said so\
                     \n    ╰────\
                     \n"
                ),
                "{root:?} {mode:?}"
            );
        }
        let b = rows(WorkspaceRel::default(), mode);
        assert!(b.contains(&format!("\n  reading {file}: denied")), "{b}");
    }
}

/// The CI box, which the line backend prints once: live, or at the end when
/// it was not printed live. It holds the tail numbered by the log's own
/// lines, the slot's log path, the fixes row, and `log: heph log` last. The
/// engine's answer moves only that last row.
#[test]
fn line_box_rows_tail_full_log_fixes_then_log_last() {
    let ws = tempfile::tempdir().expect("ws");
    let log = slot(
        &ws.path().join("s"),
        Some("f"),
        Some("f"),
        "first\nlast words\n",
    );
    let path = log.path.clone().expect("path");
    let mut rec = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(log),
        left_behind: Some(LeftBehindData {
            log_path: Some(path.clone()),
            log_readable: Some(true),
            fixes: Some(hcore::events::FixesData::NotWritten {
                reason: "killed by signal 9".to_owned(),
                detail: Vec::new(),
                cause: Some(NotWrittenCause::Signal),
            }),
            ..LeftBehindData::default()
        }),
        ..target("//web:lint", Diagnostic::new(Stage::Run, "boom"))
    };
    let c = ctx(ws.path(), RenderMode::Line);
    let rows = render_box(&rec, &c);
    assert_eq!(
        rows,
        format!(
            "✗ //web:lint\
             \n  boom\
             \n    ╭─[log · 2 lines]\
             \n  1 │ first\
             \n  2 │ last words\
             \n    ╰────\
             \n  full log: {path}\
             \n  fixes not written: killed by signal 9\
             \n  log: heph log //web:lint\
             \n"
        )
    );
    if let Some(l) = rec.left_behind.as_mut() {
        l.log_readable = Some(false);
    }
    assert_eq!(
        render_box(&rec, &c),
        rows.replace("  log: heph log //web:lint\n", "  log: none kept\n")
    );

    // A tail with no slot: no `full log:` row, and no `log:` row until the
    // engine answers. Its answer adds only that row.
    let mut tail_only = FailureRecord {
        failed_in: FailedIn::Exec,
        log: Some(LogRef {
            lines: 1,
            memory_tail: Some("line".into()),
            ..LogRef::default()
        }),
        ..target("//web:lint", Diagnostic::new(Stage::Run, "boom"))
    };
    let bare = render_box(&tail_only, &c);
    assert_eq!(
        bare,
        "✗ //web:lint\n  boom\n    ╭─[log · 1 line]\n  1 │ line\n    ╰────\n"
    );
    tail_only.left_behind = Some(LeftBehindData {
        log_readable: Some(true),
        ..LeftBehindData::default()
    });
    assert_eq!(
        render_box(&tail_only, &c),
        format!("{bare}  log: heph log //web:lint\n")
    );
    if let Some(l) = tail_only.left_behind.as_mut() {
        l.log_readable = Some(false);
    }
    assert_eq!(
        render_box(&tail_only, &c),
        format!("{bare}  log: none kept (credential material)\n")
    );
}

/// Whatever a log's bytes are, a box row shows them as text, escaped, never
/// sent. A tab is laid out to its stop, and an invalid byte is U+FFFD. At a
/// width, every row fits it, a 1 MiB line included.
#[test]
fn box_log_rows_for_adversarial_bytes() {
    let ws = tempfile::tempdir().expect("ws");
    let record = |name: &str, bytes: &[u8]| {
        let dir = ws.path().join(name);
        let log = slot(&dir, Some("f"), Some("f"), "");
        std::fs::write(dir.join(failure_log::LOG), bytes).expect("log bytes");
        FailureRecord {
            failed_in: FailedIn::Exec,
            log: Some(log),
            ..target("//p:t", Diagnostic::new(Stage::Run, "boom"))
        }
    };
    let framed = |rows: &[&str]| {
        let n = rows.len();
        let mut out = format!(
            "    ╭─[log · {n} {}]\n",
            if n == 1 { "line" } else { "lines" }
        );
        for (i, r) in rows.iter().enumerate() {
            out.push_str(&format!("  {} │ {r}\n", i + 1));
        }
        out.push_str("    ╰────\n");
        out
    };
    let cases: Vec<(&str, Vec<u8>, String)> = vec![
        ("empty", b"".to_vec(), String::new()),
        ("blank_lines", b"\n\n\n".to_vec(), framed(&["", "", ""])),
        ("no_newline", b"last".to_vec(), framed(&["last"])),
        ("crlf", b"a\r\nb\r\n".to_vec(), framed(&["a", "b"])),
        (
            "cr_progress",
            b"10%\r20%\r30%\n".to_vec(),
            framed(&["10%\\r20%\\r30%"]),
        ),
        (
            "alt_screen",
            b"x\x1b[?1049l\x1b[?1003h\x1b[2Jy\n".to_vec(),
            framed(&["x\\x1b[?1049l\\x1b[?1003h\\x1b[2Jy"]),
        ),
        (
            "osc",
            b"\x1b]8;;http://e\x07link\x1b]8;;\x07 \x1b]52;c;aGk=\x07z\n".to_vec(),
            framed(&["\\x1b]8;;http://e\\x07link\\x1b]8;;\\x07 \\x1b]52;c;aGk=\\x07z"]),
        ),
        (
            "lone_csi",
            "a\u{9b}b\n".as_bytes().to_vec(),
            framed(&["a\\u{9b}b"]),
        ),
        (
            "invalid_utf8",
            b"a\xffb\n".to_vec(),
            framed(&["a\u{fffd}b"]),
        ),
        ("nul", b"a\0b\n".to_vec(), framed(&["a\\x00b"])),
        ("tabs", b"a\tb\n".to_vec(), framed(&["a       b"])),
        ("cut_mid_utf8", b"\xc3".to_vec(), framed(&["\u{fffd}"])),
        (
            "wide",
            "日本語\u{301}\n".as_bytes().to_vec(),
            framed(&["日本語\u{301}"]),
        ),
    ];
    let narrow = RenderCtx {
        width: Some(60),
        ..RenderCtx::default()
    };
    let long = "é".repeat(1 << 20);
    for (name, bytes, rows) in &cases {
        let rec = record(name, bytes);
        assert_eq!(
            render_box(&rec, &RenderCtx::default()),
            format!("✗ //p:t\n  boom\n{rows}"),
            "{name}"
        );
    }
    for (name, bytes) in cases
        .iter()
        .map(|(n, b, _)| (*n, b.as_slice()))
        .chain([("long", long.as_bytes())])
    {
        let b = render_box(&record(name, bytes), &narrow);
        assert!(
            !b.chars().any(|c| c.is_control() && c != '\n'),
            "{name}: {b:?}"
        );
        for row in b.lines() {
            assert!(width(row) <= 60, "{name}: {row:?}");
        }
    }

    // In colour a tab's stop is counted as shown: a kept SGR takes no column.
    let rec = record("tab_sgr", b"\x1b[31ma\x1b[0m\tb\n");
    let colored = render_box(
        &rec,
        &RenderCtx {
            color: true,
            ..RenderCtx::default()
        },
    );
    assert!(
        colored.contains(" \x1b[31ma\x1b[0m       b\x1b[0m\n"),
        "{colored:?}"
    );
}

/// The fixes rows of the report box. Up to ten paths are all named, and
/// restored by name, each quoted for the shell. Past ten the rest are
/// counted, and the restore reads the full list through the command that
/// names it, never its path in heph's home. When nothing was written, the
/// row says why.
#[test]
fn report_box_fixes_rows() {
    let with = |fixes: hcore::events::FixesData| FailureRecord {
        left_behind: Some(LeftBehindData {
            fixes: Some(fixes),
            ..LeftBehindData::default()
        }),
        ..target("//web:lint", Diagnostic::new(Stage::Run, "boom"))
    };
    let written = |paths: Vec<String>| hcore::events::FixesData::Written {
        root: "/src/acme".to_owned(),
        paths,
        list: Some("/h/.heph/failures/web_lint/fixes.txt".to_owned()),
        paths_more: 0,
    };
    let c = RenderCtx {
        mode: RenderMode::Report,
        ..RenderCtx::default()
    };
    const HEAD: &str = "✗ //web:lint\n  boom\n  fixes written, target still failed (re-run \
                        to verify; codegen = \"in_place_on_success\" opts out):\n";
    const RESTORE: &str = "  restore with (takes the index version; uncommitted edits to \
                           these files are lost):\n";
    const GIT: &str = "    git -C /src/acme --literal-pathspecs checkout";

    let few = render_box(
        &with(written(vec!["web/a b.ts".into(), "web/é.ts".into()])),
        &c,
    );
    assert_eq!(
        few,
        format!("{HEAD}    web/a b.ts\n    web/é.ts\n{RESTORE}{GIT} -- 'web/a b.ts' 'web/é.ts'\n")
    );

    let names = |n: usize| (0..n).map(|i| format!("f{i}")).collect::<Vec<_>>();
    let listed: String = names(10).iter().map(|p| format!("    {p}\n")).collect();
    assert_eq!(
        render_box(&with(written(names(10))), &c),
        format!("{HEAD}{listed}{RESTORE}{GIT} -- {}\n", names(10).join(" "))
    );

    let eleven = render_box(&with(written(names(11))), &c);
    assert_eq!(
        eleven,
        format!(
            "{HEAD}{listed}    +1 more (full list: heph inspect failure //web:lint)\n\
             {RESTORE}{GIT} --pathspec-from-file=<the fixes file heph inspect failure \
             //web:lint names>\n"
        )
    );
    assert!(
        !eleven.contains("fixes.txt") && !eleven.contains("/h/.heph"),
        "{eleven}"
    );

    let killed = render_box(
        &with(hcore::events::FixesData::NotWritten {
            reason: "killed by signal 9".to_owned(),
            detail: Vec::new(),
            cause: Some(NotWrittenCause::Signal),
        }),
        &c,
    );
    assert_eq!(
        killed,
        "✗ //web:lint\n  boom\n  fixes not written: killed by signal 9\n"
    );
}

/// A streamed exec failure of `//p:t` that exited 1, leaving `left` behind.
fn streamed_with(left: LeftBehindData) -> FailureRecord {
    FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        failed_in: FailedIn::Exec,
        streamed: true,
        left_behind: Some(left),
        ..target("//p:t", Diagnostic::new(Stage::Run, "exit status 1"))
    }
}

/// What failed after a streamed failure's exit is told in lines of its own,
/// `✗ //p:t · <what>: <why>`, worded as the box words it (home redacted,
/// workspace paths relative). The exec failure, its box and its log are not
/// told again. A failure whose streamed line said it all renders nothing.
#[test]
fn streamed_failure_tells_only_what_failed_after_the_exit() {
    use hcore::events::FixesData;
    let home = tempfile::tempdir().expect("home");
    let ws = tempfile::tempdir().expect("ws");
    let (h, w) = (home.path().display(), ws.path().display());
    let ctx_in = |mode| RenderCtx {
        redact: Redact::heph_home(home.path()),
        rel: WorkspaceRel::workspace(ws.path()),
        mode,
        ..RenderCtx::default()
    };
    let not_kept = streamed_with(LeftBehindData {
        log_readable: Some(true),
        outputs_not_kept: vec![
            format!("create output tar in {h}/sandbox/p/heph-collect-artifacts"),
            "Not a directory".into(),
        ],
        ..LeftBehindData::default()
    });
    let refused = streamed_with(LeftBehindData {
        fixes: Some(FixesData::NotWritten {
            reason: "an in_place source changed while the target ran".into(),
            detail: vec![format!("{w}/p/src.txt changed while //p:t ran")],
            cause: Some(NotWrittenCause::MovedSource),
        }),
        ..LeftBehindData::default()
    });
    let written = |paths: Vec<String>| {
        streamed_with(LeftBehindData {
            fixes: Some(FixesData::Written {
                root: w.to_string(),
                paths,
                list: Some(format!("{h}/failures/p/fixes.txt")),
                paths_more: 0,
            }),
            ..LeftBehindData::default()
        })
    };
    for mode in MODES {
        let ctx = ctx_in(mode);
        assert_eq!(
            render_failure(&not_kept, &ctx),
            "✗ //p:t · failure_out not kept: create output tar in \
             <heph home>/sandbox/p/heph-collect-artifacts: Not a directory\n\
             \x20 this run's failure_out is lost; its log: heph log //p:t\n",
            "{mode:?}"
        );
        assert_eq!(
            render_failure(&refused, &ctx),
            "✗ //p:t · fixes not written: an in_place source changed while the target ran\n\
             \x20 p/src.txt changed while //p:t ran\n",
            "{mode:?}"
        );
        let fixed = render_failure(&written(vec!["p/a.go".into()]), &ctx);
        assert!(
            fixed.starts_with("✗ //p:t · fixes written, target still failed"),
            "{mode:?}: {fixed}"
        );
        assert!(fixed.contains("\n    p/a.go\n"), "{mode:?}: {fixed}");
        assert!(fixed.contains("restore with"), "{mode:?}: {fixed}");
        // With more paths than the box names, a CI log names the list by its
        // path, and the report by the command that prints it.
        let many: Vec<String> = (0..40).map(|i| format!("p/f{i}.go")).collect();
        let fixed = render_failure(&written(many), &ctx);
        match mode {
            RenderMode::Line => assert!(fixed.contains("fixes.txt"), "{fixed}"),
            RenderMode::Report => {
                assert!(fixed.contains("heph inspect failure //p:t"), "{fixed}");
                assert!(!fixed.contains(&h.to_string()), "{fixed}");
            }
        }
        for drawn in [
            render_failure(&not_kept, &ctx),
            render_failure(&refused, &ctx),
            fixed,
        ] {
            assert!(!drawn.contains('│'), "no box: {drawn}");
            assert!(!drawn.contains("exit status"), "not told again: {drawn}");
        }
    }
    // Nothing failed after the exit: the streamed line said it all.
    let told = streamed_with(LeftBehindData {
        fixes: Some(FixesData::Written {
            root: w.to_string(),
            paths: Vec::new(),
            list: None,
            paths_more: 0,
        }),
        ..LeftBehindData::default()
    });
    assert!(told.told_in_full());
    assert_eq!(render_failure(&told, &RenderCtx::default()), "");
    // Not streamed: the box, which says it as its message and rows.
    let boxed = FailureRecord {
        streamed: false,
        ..not_kept.clone()
    };
    assert_eq!(
        render_failure(&boxed, &ctx_in(RenderMode::Line)),
        render_box(&boxed, &ctx_in(RenderMode::Line))
    );
    // Painted: the header in the streamed line's red bold.
    let painted = render_failure(
        &not_kept,
        &RenderCtx {
            color: true,
            ..ctx_in(RenderMode::Line)
        },
    );
    assert!(
        painted.starts_with(&paint("✗ //p:t", Tone::RedBold, true)),
        "{painted:?}"
    );
}

/// A box says what failed after the exit in rows of its own, each once: why
/// its failure_out was not kept, and what its write-back's error said. A
/// record's message never says them, so the rows are the same whether the
/// message is a driver's own diagnostic or the status heph made. They are
/// worded as the box words text (home redacted, workspace paths relative).
/// Past the cap, the failure's one line names each from the typed fields.
#[test]
fn boxed_diagnostic_says_what_failed_after_the_exit_once() {
    use hcore::events::FixesData;
    let home = tempfile::tempdir().expect("home");
    let ws = tempfile::tempdir().expect("ws");
    let (h, w) = (home.path().display(), ws.path().display());
    let boxed = |message: &str, is_end: bool, fixes| FailureRecord {
        exit: Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        }),
        message_is_end: is_end,
        failed_in: FailedIn::Exec,
        left_behind: Some(LeftBehindData {
            log_readable: Some(true),
            outputs_not_kept: vec![
                format!("create output tar in {h}/sandbox/p"),
                "Not a directory".into(),
            ],
            fixes: Some(fixes),
            ..LeftBehindData::default()
        }),
        ..target("//p:t", Diagnostic::new(Stage::Run, message))
    };
    let failed = FixesData::NotWritten {
        reason: hcore::events::WRITE_FAILED_REASON.into(),
        detail: vec!["permission denied".into()],
        cause: Some(NotWrittenCause::WriteFailed),
    };
    let refused = FixesData::NotWritten {
        reason: "an in_place source changed while the target ran".into(),
        detail: vec![format!("{w}/p/src.txt changed while //p:t ran")],
        cause: Some(NotWrittenCause::MovedSource),
    };
    let not_kept_row = "  failure_out not kept: create output tar in <heph home>/sandbox/p: \
                        Not a directory";
    for mode in MODES {
        let ctx = RenderCtx {
            redact: Redact::heph_home(home.path()),
            rel: WorkspaceRel::workspace(ws.path()),
            mode,
            ..RenderCtx::default()
        };
        let once = |drawn: &str, what: &str| {
            assert_eq!(drawn.matches(what).count(), 1, "{mode:?} {what}: {drawn}");
        };

        // A driver's own diagnostic, and the status heph made the message
        // of when there is none: the rows are the same.
        for (message, is_end) in [("go vet found 2 issues", false), ("exit status 1", true)] {
            let drawn = render_failure(&boxed(message, is_end, failed.clone()), &ctx);
            assert!(
                drawn.lines().any(|l| l == not_kept_row),
                "{mode:?}: {drawn}"
            );
            once(&drawn, "failure_out not kept");
            once(&drawn, message);
            // A failed write says its error on the row, as the streamed line
            // does. No row says "the error says why" when no error shows.
            assert!(
                drawn
                    .lines()
                    .any(|l| l == "  fixes not written: the write failed: permission denied"),
                "{mode:?}: {drawn}"
            );
            once(&drawn, "fixes not written");
            once(&drawn, "permission denied");
            assert!(!drawn.contains("the error says why"), "{mode:?}: {drawn}");
            // The failure_out's row first, then the write-back's.
            let (not_kept, fixes) = (
                drawn.find("failure_out not kept").expect("not kept"),
                drawn.find("fixes not written").expect("fixes"),
            );
            assert!(not_kept < fixes, "{mode:?}: {drawn}");

            let drawn = render_failure(&boxed(message, is_end, refused.clone()), &ctx);
            once(&drawn, "failure_out not kept");
            assert!(
                drawn.contains(
                    "  fixes not written: an in_place source changed while the target ran\n\
                     \x20   p/src.txt changed while //p:t ran\n"
                ),
                "{mode:?}: {drawn}"
            );
            once(&drawn, "fixes not written");
            once(&drawn, "src.txt changed");

            // Past the cap: the one line names each fact, typed, once.
            let line = one_line(&boxed(message, is_end, failed.clone()), &ctx);
            assert_eq!(
                line,
                if is_end {
                    "✗ //p:t · exit status 1 · failure_out not kept · fixes not written".to_owned()
                } else {
                    format!(
                        "✗ //p:t · exit status 1 · {message} · failure_out not kept · fixes not \
                         written"
                    )
                },
                "{mode:?}"
            );
        }
    }
    // Neither fact: the one line adds nothing.
    let plain = target(
        "//p:t",
        Diagnostic::new(Stage::Run, "go vet found 2 issues"),
    );
    assert_eq!(
        one_line(&plain, &RenderCtx::default()),
        "✗ //p:t · go vet found 2 issues"
    );
}

/// Past the report's box cap, a streamed failure's overflow line is its
/// first after-exit line, never the exec failure told again.
#[test]
fn report_overflow_line_of_a_streamed_failure() {
    let not_kept = streamed_with(LeftBehindData {
        outputs_not_kept: vec!["create output tar".into(), "Not a directory".into()],
        ..LeftBehindData::default()
    });
    let mut recs = vec![target("//p:t", Diagnostic::new(Stage::Run, "boom")); BOX_CAP];
    recs.push(not_kept);
    let report = render_report(&recs, &RenderCtx::default());
    let last = report.lines().rev().nth(1).expect("the overflow line");
    assert_eq!(
        last,
        "✗ //p:t · failure_out not kept: create output tar: Not a directory"
    );
    // Cut to the width before it is painted, as `one_line` is.
    let narrow = render_report(
        &recs,
        &RenderCtx {
            width: Some(40),
            color: true,
            ..RenderCtx::default()
        },
    );
    let last = narrow.lines().rev().nth(1).expect("the overflow line");
    let want = cut_right(
        "✗ //p:t · failure_out not kept: create output tar: Not a directory",
        40,
    );
    assert_eq!(last, paint(&want, Tone::RedBold, true), "{narrow:?}");
    assert!(want.ends_with(ELLIPSIS), "{want}");

    // With both facts, the failure_out's line names the fixes' after it.
    // Fixes alone are their own first line.
    use hcore::events::FixesData;
    let overflow = |left: LeftBehindData| {
        let mut recs = vec![target("//p:t", Diagnostic::new(Stage::Run, "boom")); BOX_CAP];
        recs.push(streamed_with(left));
        let report = render_report(&recs, &RenderCtx::default());
        report
            .lines()
            .rev()
            .nth(1)
            .expect("the overflow line")
            .to_owned()
    };
    let written = FixesData::Written {
        root: "/w".into(),
        paths: vec!["a.rs".into()],
        list: None,
        paths_more: 0,
    };
    let not_written = FixesData::NotWritten {
        reason: "the source moved".into(),
        detail: Vec::new(),
        cause: None,
    };
    for (fixes, said) in [
        (written.clone(), "fixes written"),
        (not_written, "fixes not written"),
    ] {
        assert_eq!(
            overflow(LeftBehindData {
                outputs_not_kept: vec!["create output tar".into(), "Not a directory".into()],
                fixes: Some(fixes),
                ..LeftBehindData::default()
            }),
            format!("✗ //p:t · failure_out not kept: create output tar: Not a directory · {said}")
        );
    }
    let alone = overflow(LeftBehindData {
        fixes: Some(written),
        ..LeftBehindData::default()
    });
    assert!(
        alone.starts_with("✗ //p:t · fixes written, target still failed"),
        "{alone}"
    );
    assert!(!alone.ends_with(" · fixes written"), "{alone}");
}

/// A failure its streamed line told in full takes no place in the report,
/// wherever it sits: it leaves no blank line among the boxes, and it is not
/// counted past the cap.
#[test]
fn report_leaves_out_a_failure_told_in_full() {
    let told = streamed_with(LeftBehindData::default());
    assert!(told.told_in_full());
    let boxed = |a: &str| target(a, Diagnostic::new(Stage::Run, "boom"));
    let without = render_report(&[boxed("//p:a"), boxed("//p:b")], &RenderCtx::default());
    let with = render_report(
        &[told.clone(), boxed("//p:a"), told.clone(), boxed("//p:b")],
        &RenderCtx::default(),
    );
    assert_eq!(with, without);
    assert!(!with.starts_with('\n'), "{with:?}");

    let mut recs = vec![boxed("//p:a"); BOX_CAP];
    recs.push(told.clone());
    let report = render_report(&recs, &RenderCtx::default());
    assert!(!report.contains("more: heph inspect"), "{report}");
    recs.push(boxed("//p:z"));
    let report = render_report(&recs, &RenderCtx::default());
    assert!(
        report.ends_with("\n1 more: heph inspect failure --json <addr>\n"),
        "{report}"
    );
}

/// A streamed failure's after-exit lines show text from the run's error.
/// Control bytes in it are escaped, never sent. A multi-line text keeps its
/// first line on the header and the rest two spaces in. A trailing newline
/// adds no empty line.
#[test]
fn after_exit_lines_escape_control_bytes_and_indent_lines() {
    use hcore::events::FixesData;
    let ctx = RenderCtx::default();
    let hostile = streamed_with(LeftBehindData {
        outputs_not_kept: vec!["tar \x1b[2J cleared".into()],
        fixes: Some(FixesData::NotWritten {
            reason: "an in_place source changed while the target ran".into(),
            detail: vec!["src \x1b[2J moved".into()],
            cause: Some(NotWrittenCause::MovedSource),
        }),
        ..LeftBehindData::default()
    });
    let drawn = render_failure(&hostile, &ctx);
    assert!(!drawn.contains('\x1b'), "{drawn:?}");
    assert_eq!(drawn.matches("[2J").count(), 2, "{drawn:?}");

    let multi = streamed_with(LeftBehindData {
        outputs_not_kept: vec!["a\nb\nc\n".into()],
        fixes: Some(FixesData::NotWritten {
            reason: "an in_place source changed while the target ran".into(),
            detail: vec!["d\ne\nf\n".into()],
            cause: Some(NotWrittenCause::MovedSource),
        }),
        ..LeftBehindData::default()
    });
    assert_eq!(
        render_failure(&multi, &ctx),
        "✗ //p:t · failure_out not kept: a\n\
         \x20 b\n\
         \x20 c\n\
         \x20 this run's failure_out is lost; its log: heph log //p:t\n\
         ✗ //p:t · fixes not written: an in_place source changed while the target ran\n\
         \x20 d\n\
         \x20 e\n\
         \x20 f\n"
    );
    let failed = streamed_with(LeftBehindData {
        fixes: Some(FixesData::NotWritten {
            reason: hcore::events::WRITE_FAILED_REASON.into(),
            detail: vec!["g\nh\n".into()],
            cause: Some(NotWrittenCause::WriteFailed),
        }),
        ..LeftBehindData::default()
    });
    assert_eq!(
        render_failure(&failed, &ctx),
        "✗ //p:t · fixes not written: the write failed: g\n\x20 h\n"
    );
}

/// With both facts on one record, in both modes, the failure_out line comes
/// first, then the write-back's. Each has a header of its own, and no fact
/// has two.
#[test]
fn after_exit_lines_tell_both_facts_in_order() {
    use hcore::events::FixesData;
    let not_kept = vec!["create output tar".to_owned(), "Not a directory".to_owned()];
    let refused = streamed_with(LeftBehindData {
        outputs_not_kept: not_kept.clone(),
        fixes: Some(FixesData::NotWritten {
            reason: hcore::events::WRITE_FAILED_REASON.into(),
            detail: vec!["write p/a.go".into(), "permission denied".into()],
            cause: Some(NotWrittenCause::WriteFailed),
        }),
        ..LeftBehindData::default()
    });
    let written = streamed_with(LeftBehindData {
        outputs_not_kept: not_kept,
        fixes: Some(FixesData::Written {
            root: "/w".into(),
            paths: vec!["p/a.go".into()],
            list: None,
            paths_more: 0,
        }),
        ..LeftBehindData::default()
    });
    for mode in MODES {
        let ctx = RenderCtx {
            mode,
            ..RenderCtx::default()
        };
        for (rec, second, fixes_heads) in [
            (
                &refused,
                "✗ //p:t · fixes not written: the write failed: write p/a.go: permission denied",
                1,
            ),
            (&written, "✗ //p:t · fixes written, target still failed", 0),
        ] {
            let drawn = render_failure(rec, &ctx);
            let heads: Vec<&str> = drawn.lines().filter(|l| l.starts_with("✗ ")).collect();
            assert_eq!(heads.len(), 2, "{mode:?}: {drawn}");
            assert_eq!(
                heads.first().copied(),
                Some("✗ //p:t · failure_out not kept: create output tar: Not a directory"),
                "{mode:?}: {drawn}"
            );
            assert!(
                heads.get(1).is_some_and(|l| l.starts_with(second)),
                "{mode:?}: {drawn}"
            );
            assert_eq!(
                drawn.matches("fixes not written").count(),
                fixes_heads,
                "{mode:?}: {drawn}"
            );
        }
    }
}

/// A streamed failure that kept its `failure_out` matches or its sandbox
/// says so in lines of its own, as its box would. `kept:` names the kept
/// groups and where they are: the slot's `out/` in a CI log, the command
/// that lists them on the report. The sandbox is named as the box's
/// `sandbox:` row names it. Each is told from its typed field, and what
/// failed after the exit comes first.
#[test]
fn streamed_failure_tells_what_it_kept() {
    use hcore::events::{FixesData, KeptGroup};
    let kept = LeftBehindData {
        outputs: Some("/h/failures/p_t/out".into()),
        kept: vec![KeptGroup {
            name: "report".into(),
            dir: true,
            files: 1,
        }],
        ..LeftBehindData::default()
    };
    let sandbox = LeftBehindData {
        sandbox: Some("/w/.heph/sandbox/p/__target_t (kept)".into()),
        ..LeftBehindData::default()
    };
    let kept_row = |mode| match mode {
        RenderMode::Line => "report/ (1 file) · /h/failures/p_t/out",
        RenderMode::Report => "report/ (1 file) · heph inspect failure //p:t",
    };
    for mode in MODES {
        let ctx = RenderCtx {
            mode,
            ..RenderCtx::default()
        };
        let rec = streamed_with(kept.clone());
        assert!(rec.told_after_exit(), "{mode:?}");
        assert_eq!(
            render_failure(&rec, &ctx),
            format!("✗ //p:t · kept: {}\n", kept_row(mode)),
            "{mode:?}"
        );
        // The box's own row, so the two cannot word it differently.
        let boxed = FailureRecord {
            streamed: false,
            ..rec
        };
        assert!(
            render_box(&boxed, &ctx).contains(&format!("\n  outputs: {}\n", kept_row(mode))),
            "{mode:?}"
        );

        let rec = streamed_with(sandbox.clone());
        assert!(rec.told_after_exit(), "{mode:?}");
        assert_eq!(
            render_failure(&rec, &ctx),
            "✗ //p:t · sandbox: /w/.heph/sandbox/p/__target_t (kept)\n",
            "{mode:?}"
        );

        let rec = streamed_with(LeftBehindData {
            fixes: Some(FixesData::Written {
                root: "/w".into(),
                paths: vec!["p/a.go".into()],
                list: None,
                paths_more: 0,
            }),
            ..LeftBehindData {
                sandbox: sandbox.sandbox.clone(),
                ..kept.clone()
            }
        });
        let drawn = render_failure(&rec, &ctx);
        let heads: Vec<&str> = drawn.lines().filter(|l| l.starts_with("✗ ")).collect();
        assert_eq!(heads.len(), 3, "{mode:?}: {drawn}");
        assert!(
            heads
                .first()
                .is_some_and(|l| l.starts_with("✗ //p:t · fixes written")),
            "{mode:?}: {drawn}"
        );
        assert_eq!(
            heads.get(1..),
            Some(
                [
                    "✗ //p:t · sandbox: /w/.heph/sandbox/p/__target_t (kept)",
                    format!("✗ //p:t · kept: {}", kept_row(mode)).as_str(),
                ]
                .as_slice()
            ),
            "{mode:?}: {drawn}"
        );
    }
    // Neither kept: the streamed line said it all.
    assert!(streamed_with(LeftBehindData::default()).told_in_full());
}

/// Under `--frozen` or after a signal, nothing is written or attempted. A
/// streamed failure's line then says the reason alone, no detail under it.
#[test]
fn after_exit_lines_of_frozen_and_signal() {
    use hcore::events::FixesData;
    for (reason, cause) in [
        (
            "--frozen checks the tree, it never writes it",
            NotWrittenCause::Frozen,
        ),
        (
            "killed by signal 9; nothing was written, re-run",
            NotWrittenCause::Signal,
        ),
    ] {
        let rec = streamed_with(LeftBehindData {
            fixes: Some(FixesData::NotWritten {
                reason: reason.into(),
                detail: Vec::new(),
                cause: Some(cause),
            }),
            ..LeftBehindData::default()
        });
        for mode in MODES {
            let ctx = RenderCtx {
                mode,
                ..RenderCtx::default()
            };
            assert_eq!(
                render_failure(&rec, &ctx),
                format!("✗ //p:t · fixes not written: {reason}\n"),
                "{mode:?}"
            );
        }
    }
}

/// A failed write's line comes from the record's typed cause, never from its
/// reason's words. A reason worded otherwise still gets `the write failed:
/// <its error>`. The box's reason text alone, under another cause, does not.
#[test]
fn after_exit_write_failed_line_follows_the_cause_not_the_reason() {
    use hcore::events::FixesData;
    let with = |reason: &str, cause| {
        streamed_with(LeftBehindData {
            fixes: Some(FixesData::NotWritten {
                reason: reason.into(),
                detail: vec!["permission denied".into()],
                cause: Some(cause),
            }),
            ..LeftBehindData::default()
        })
    };
    for mode in MODES {
        let ctx = RenderCtx {
            mode,
            ..RenderCtx::default()
        };
        assert_eq!(
            render_failure(
                &with("worded otherwise", NotWrittenCause::WriteFailed),
                &ctx
            ),
            "✗ //p:t · fixes not written: the write failed: permission denied\n",
            "{mode:?}"
        );
        assert_eq!(
            render_failure(
                &with(
                    hcore::events::WRITE_FAILED_REASON,
                    NotWrittenCause::MovedSource
                ),
                &ctx
            ),
            format!(
                "✗ //p:t · fixes not written: {}\n  permission denied\n",
                hcore::events::WRITE_FAILED_REASON
            ),
            "{mode:?}"
        );
    }
}

/// An older record has no typed cause, and a newer host's record can have an
/// unknown one. Both get the generic row: the reason as written and its
/// detail under it, even when the reason is the write-failed one.
#[test]
fn after_exit_line_of_a_record_without_a_cause_is_the_generic_row() {
    let old = r#"{"kind":"not_written","reason":"the write failed: the error says why","detail":["permission denied"]}"#;
    for json in [
        old.to_owned(),
        old.replace('}', r#","cause":"from_the_future"}"#),
    ] {
        let fixes = serde_json::from_str(&json).expect("an old record decodes");
        let rec = streamed_with(LeftBehindData {
            fixes: Some(fixes),
            ..LeftBehindData::default()
        });
        assert_eq!(
            render_failure(&rec, &RenderCtx::default()),
            "✗ //p:t · fixes not written: the write failed: the error says why\n\
             \x20 permission denied\n",
            "{json}"
        );
    }
}

/// A credential with no source that applies draws one row per source from
/// the typed walk, with its fix on the row, then the sources the record left
/// out. The same fixes as `credential_source` hints are not drawn again.
/// Another kind of hint still is.
#[test]
fn credential_walk_one_row_per_source_and_no_hint_twice() {
    let source = |index: u32, var: &str| hcore::failure::CredentialSourceData {
        index,
        source: format!("env({var})"),
        chosen: false,
        skipped: Some(format!("{var} unset")),
        hint: format!("set {var} in this environment"),
    };
    let walk = CredentialWalkData {
        addr: "//auth:tok".into(),
        sources: vec![source(0, "API_TOKEN"), source(1, "CI_TOKEN")],
        more: 3,
    };
    let mut d = Diagnostic::new(Stage::Run, "credential //auth:tok — no source applies here");
    for s in &walk.sources {
        d = d.with_hint(Hint::new(HintKind::CredentialSource, s.hint.clone()));
    }
    let rec = FailureRecord {
        boundary: Some("credentials".into()),
        credential_walk: Some(walk),
        ..target(
            "//p:t",
            d.with_hint(Hint::new(HintKind::Other, "see heph auth explain")),
        )
    };
    for mode in MODES {
        let b = render_box(
            &rec,
            &RenderCtx {
                mode,
                ..RenderCtx::default()
            },
        );
        assert_eq!(
            b,
            "✗ //p:t\n\
             \x20 credential //auth:tok — no source applies here\n\
             \x20 1. env(API_TOKEN): API_TOKEN unset → set API_TOKEN in this environment\n\
             \x20 2. env(CI_TOKEN): CI_TOKEN unset → set CI_TOKEN in this environment\n\
             \x20 +3 more sources\n\
             \x20 see heph auth explain\n",
            "{mode:?}"
        );
    }
}
