//! The approval view wired into [`TuiProgressView`]: the lockout, the
//! decide-and-move-on flow, which screens decide, and what its frames draw.
//! Timing runs on an injected clock: every call takes its `now_ms`.

use std::path::Path;

use ratatui::style::Color;
use ratatui::text::Line;
use tokio::sync::oneshot::error::TryRecvError;

use super::TuiProgressView;
use super::test_events::{T0, at, start};
use crate::tui::app::{Decide, TUIAppView};
use crate::tui::approval::{ApprovalAlert, ApprovalCenter, ApprovalNoticeView, ApprovalTicket};
use crate::tui::dashboard::Tab;
use crate::tui::dashboard::approval::{FLASH_HINT, FLASH_MS, LOCKOUT_MS, test_store};
use crate::tui::session::ApprovalStanding;

const COLS: u16 = 120;
const ROWS: u16 = 24;

/// A live view on `center`, its glyph static so frames compare as text.
fn view(center: &ApprovalCenter) -> TuiProgressView {
    let mut v = TuiProgressView::new("heph r build //p:...").with_approval(center.clone());
    v.motion = false;
    v
}

fn texts(lines: &[Line<'static>]) -> Vec<String> {
    lines.iter().map(ToString::to_string).collect()
}

fn frame(v: &mut TuiProgressView, now: u64) -> Vec<String> {
    texts(&v.render_full(now, COLS, ROWS))
}

/// The decision keys' hint colour on the frame at `now`.
fn hint_color(v: &mut TuiProgressView, now: u64) -> Option<Color> {
    let lines = v.render_full(now, COLS, ROWS);
    lines
        .last()
        .and_then(|l| l.spans.get(1))
        .and_then(|s| s.style.fg)
}

fn pending(t: &mut ApprovalTicket) -> bool {
    matches!(t.rx.try_recv(), Err(TryRecvError::Empty))
}

/// A notice kept in the store under `home`.
fn notice(home: &Path, name: &str, content: &str) -> ApprovalNoticeView {
    test_store::kept(home, name, content)
}

/// A view reading its notices from the store under `home`.
fn with_store(v: TuiProgressView, home: &Path) -> TuiProgressView {
    v.with_notices(test_store::roots(home), test_store::read)
}

/// Frames at `now` until the notice reader has answered (it reads on a
/// thread of its own), then that frame.
fn settled(v: &mut TuiProgressView, now: u64, cols: u16, rows: u16) -> Vec<Line<'static>> {
    for _ in 0..400 {
        let f = v.render_full(now, cols, rows);
        if !texts(&f).iter().any(|r| r.contains("reading the notice")) {
            return f;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the notice reader never answered");
}

/// y, n, Y and N at 0 s and 0.4 s leave the request pending and are not
/// replayed at 0.5 s. At 0.5 s they act. The hint is greyed until then, and
/// nothing else on screen changes. After y the view moves to the next
/// request, which starts its own lockout: a y 0.1 s later is dropped.
/// Switching notice tabs does not restart the lockout. Esc at 0 s goes back.
#[test]
fn approve_armed_after_delay() {
    for decide in [
        Decide::Approve,
        Decide::Reject,
        Decide::ApproveAll,
        Decide::RejectAll,
    ] {
        let center = ApprovalCenter::new();
        let build = center.build();
        let mut t = center.request(&build, "//p:a".into(), Vec::new());
        let mut v = view(&center);
        assert!(v.approval_open());
        let at0 = frame(&mut v, T0);
        assert_eq!(hint_color(&mut v, T0), Some(Color::DarkGray), "{at0:#?}");
        v.approval_decide(decide, T0);
        v.advance(T0 + 400);
        let at400 = frame(&mut v, T0 + 400);
        v.approval_decide(decide, T0 + 400);
        assert_eq!(
            hint_color(&mut v, T0 + LOCKOUT_MS - 1),
            Some(Color::DarkGray)
        );
        v.advance(T0 + LOCKOUT_MS);
        let at500 = frame(&mut v, T0 + LOCKOUT_MS);
        assert_eq!(hint_color(&mut v, T0 + LOCKOUT_MS), Some(Color::Yellow));
        assert_eq!(at0, at400, "{decide:?}: the lockout changes nothing");
        assert_eq!(
            at0, at500,
            "{decide:?}: arming changes only the hint's colour"
        );
        assert!(pending(&mut t), "{decide:?}: dropped, not replayed");
        assert!(center.standing().is_none(), "{decide:?}");

        v.approval_decide(decide, T0 + LOCKOUT_MS);
        let approve = matches!(decide, Decide::Approve | Decide::ApproveAll);
        assert_eq!(t.rx.try_recv(), Ok(approve), "{decide:?} at 0.5 s");
        let standing = match decide {
            Decide::ApproveAll => Some(ApprovalStanding::Approve),
            Decide::RejectAll => Some(ApprovalStanding::Reject),
            Decide::Approve | Decide::Reject => None,
        };
        assert_eq!(center.standing(), standing, "{decide:?}");
    }

    // The next request gets its own lockout; a notice tab keeps the clock.
    let home = tempfile::tempdir().expect("tempdir");
    let center = ApprovalCenter::new();
    let build = center.build();
    let mut a = center.request(&build, "//p:a".into(), Vec::new());
    let mut b = center.request(
        &build,
        "//p:b".into(),
        vec![
            notice(home.path(), "plan", "the plan"),
            notice(home.path(), "changelog", "the changes"),
        ],
    );
    let mut v = with_store(view(&center), home.path());
    assert!(v.approval_open());
    drop(frame(&mut v, T0));
    v.approval_decide(Decide::Approve, T0 + LOCKOUT_MS);
    assert_eq!(a.rx.try_recv(), Ok(true));
    // During the flash a key is dropped, and the hint row says so.
    let flashing = frame(&mut v, T0 + LOCKOUT_MS + 1).join("\n");
    assert!(
        flashing.contains(FLASH_HINT) && !flashing.contains("y approve"),
        "{flashing}"
    );
    let next = T0 + LOCKOUT_MS + FLASH_MS;
    v.advance(next);
    let f = frame(&mut v, next);
    assert!(f[2].contains("//p:b"), "moved on: {f:#?}");
    v.approval_decide(Decide::Approve, next + 100);
    assert!(pending(&mut b), "a second y 0.1 s later is dropped");
    v.tab(true);
    let f = frame(&mut v, next + 200);
    assert!(f[2].contains("//p:b"), "{f:#?}");
    v.approval_decide(Decide::Approve, next + LOCKOUT_MS - 1);
    assert!(pending(&mut b));
    v.approval_decide(Decide::Approve, next + LOCKOUT_MS);
    assert_eq!(
        b.rx.try_recv(),
        Ok(true),
        "the tab switch did not restart the clock"
    );
    v.advance(next + LOCKOUT_MS + FLASH_MS);
    assert!(!v.in_approval_view(), "none left: the view closes");

    // Esc decides nothing, so it works at once.
    let mut c = center.request(&build, "//p:c".into(), Vec::new());
    assert!(v.approval_open());
    drop(frame(&mut v, T0));
    v.back_to_main();
    assert!(!v.in_approval_view() && !v.full_screen());
    assert!(pending(&mut c), "Esc leaves it pending");
}

/// The run's view alerts once when a request joins its queue, naming the
/// newest and how many are pending. It does not alert again while that
/// request is pending, and alerts once for several queued between two asks. A
/// request that joins later alerts again. These never alert: a decision, a
/// request cancelled before the view asked, and a request that a standing Y
/// decided before it queued.
#[test]
fn a_request_joining_the_queue_rings_the_bell() {
    let center = ApprovalCenter::new();
    let mut v = view(&center);
    let alert = |addr: &str, pending| {
        Some(ApprovalAlert {
            addr: addr.to_owned(),
            pending,
        })
    };
    assert_eq!(v.take_approval_bell(), None, "nothing pending");

    let build = center.build();
    let one = center.request(&build, "//p:one".into(), Vec::new());
    assert_eq!(v.take_approval_bell(), alert("//p:one", 1), "the first");
    assert_eq!(v.take_approval_bell(), None, "still pending: it has rung");

    let two = center.request(&build, "//p:two".into(), Vec::new());
    let _three = center.request(&build, "//p:three".into(), Vec::new());
    assert_eq!(
        v.take_approval_bell(),
        alert("//p:three", 3),
        "two queued between asks: the newest"
    );
    assert_eq!(v.take_approval_bell(), None, "both have rung");

    drop(center.request(&build, "//p:gone".into(), Vec::new()));
    assert_eq!(
        v.take_approval_bell(),
        None,
        "cancelled before it was asked about"
    );

    assert!(center.respond(one.seq, true, Vec::new()).is_some());
    assert_eq!(v.take_approval_bell(), None, "a decision");

    drop(center.set_standing(two.seq, ApprovalStanding::Approve));
    let _four = center.request(&build, "//p:four".into(), Vec::new());
    assert_eq!(
        v.take_approval_bell(),
        None,
        "decided by Y before it queued"
    );

    drop(build);
    let _five = center.request(&center.build(), "//p:five".into(), Vec::new());
    assert_eq!(
        v.take_approval_bell(),
        alert("//p:five", 1),
        "a request in a later build"
    );
}

/// With a request pending, no decision key decides on the line, the
/// dashboard (its list and the Approvals tab) or a target screen. The
/// backend routes the keys only while the approval view is up, and the view
/// decides nothing without it. On a target screen, `n` stays a log search's
/// next match.
#[test]
fn decision_keys_only_in_approval_view() {
    use crate::tui::app::ScreenKey;
    use crate::tui::backend::interactive::{decision_key, screen_key};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    for (c, decide) in [
        ('y', Decide::Approve),
        ('n', Decide::Reject),
        ('Y', Decide::ApproveAll),
        ('N', Decide::RejectAll),
    ] {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        assert_eq!(decision_key(&key, false), None, "{c} off the view");
        assert_eq!(decision_key(&key, true), Some(decide), "{c} in the view");
        let ctrl = KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(decision_key(&ctrl, true), None, "ctrl-{c}");
    }
    assert_eq!(screen_key(KeyCode::Char('n')), Some(ScreenKey::Next));
    assert_eq!(screen_key(KeyCode::Char('N')), Some(ScreenKey::Prev));

    let center = ApprovalCenter::new();
    let mut t = center.request(&center.build(), "//p:gate".into(), Vec::new());
    let mut v = view(&center);
    v.apply(&at(0, start("//p:gate")));
    v.apply(&at(0, start("//p:other")));
    let mut screens = Vec::new();
    let now = T0 + 10_000;
    let press_all = |v: &mut TuiProgressView, now: u64| {
        for d in [
            Decide::Approve,
            Decide::Reject,
            Decide::ApproveAll,
            Decide::RejectAll,
        ] {
            v.approval_decide(d, now);
        }
    };

    // The line.
    drop(v.render("⠋", now, COLS, 2));
    screens.push(("line", v.in_approval_view()));
    press_all(&mut v, now + LOCKOUT_MS);
    // The dashboard's All list, its ✦ row selected.
    v.open_dashboard();
    let f = frame(&mut v, now);
    assert!(f.iter().any(|r| r.contains("awaits approval")), "{f:#?}");
    screens.push(("dashboard", v.in_approval_view()));
    press_all(&mut v, now + LOCKOUT_MS);
    // The Approvals tab.
    v.list.set_tab(Tab::Approvals);
    let f = frame(&mut v, now);
    assert!(f.iter().any(|r| r.contains("awaits approval")), "{f:#?}");
    screens.push(("approvals tab", v.in_approval_view()));
    press_all(&mut v, now + LOCKOUT_MS);
    // A target screen.
    v.list.set_tab(Tab::All);
    let other = v.state.dash.id("//p:other").expect("in the model");
    v.list.select(other);
    v.open_selected(false);
    let f = frame(&mut v, now);
    assert!(v.target.is_some(), "{f:#?}");
    screens.push(("target", v.in_approval_view()));
    press_all(&mut v, now + LOCKOUT_MS);

    for (screen, in_view) in screens {
        assert!(!in_view, "{screen} is not the approval view");
    }
    assert!(pending(&mut t), "still pending");
    assert!(center.standing().is_none());
}

/// The decide-and-move-on flow, opened from the Approvals tab on the second
/// of three requests. y decides that one. The header shows the decision for
/// 1 s, then the oldest pending request comes up. Y there decides it and the
/// third, and a request that arrives later is approved without a prompt. The
/// view closes back to the dashboard, and the line and the title row show the
/// standing decision. N does the same for rejection.
#[test]
fn approval_view_decides_and_moves_on() {
    for (all, approve, indicator) in [
        (Decide::ApproveAll, true, "auto-approving (Y)"),
        (Decide::RejectAll, false, "auto-rejecting (N)"),
    ] {
        let center = ApprovalCenter::new();
        let build = center.build();
        let mut v = view(&center);
        let mut tickets: Vec<ApprovalTicket> = ["//p:a", "//p:b", "//p:c"]
            .into_iter()
            .map(|addr| {
                v.apply(&at(0, start(addr)));
                center.request(&build, addr.into(), Vec::new())
            })
            .collect();
        v.open_dashboard();
        v.list.set_tab(Tab::Approvals);
        let b = v.state.dash.id("//p:b").expect("in the model");
        drop(frame(&mut v, T0));
        v.list.select(b);
        v.open_selected(false);
        assert!(v.in_approval_view());
        let f = frame(&mut v, T0);
        assert!(
            f[2].contains("//p:b") && f[2].contains("2 of 3 pending"),
            "{f:#?}"
        );

        // y decides the request on screen, not the front of the queue.
        v.approval_decide(Decide::Approve, T0 + LOCKOUT_MS);
        assert_eq!(tickets[1].rx.try_recv(), Ok(true));
        assert!(pending(&mut tickets[0]) && pending(&mut tickets[2]));
        for now in [T0 + LOCKOUT_MS, T0 + LOCKOUT_MS + FLASH_MS - 1] {
            v.advance(now);
            let f = frame(&mut v, now);
            assert!(
                f[2].contains("✓ approved //p:b"),
                "the decision shows: {f:#?}"
            );
        }
        let next = T0 + LOCKOUT_MS + FLASH_MS;
        v.advance(next);
        let f = frame(&mut v, next);
        assert!(
            f[2].contains("//p:a") && f[2].contains("1 of 2 pending"),
            "{f:#?}"
        );

        // Y/N: this request, the one still queued, and every later one.
        v.approval_decide(all, next + LOCKOUT_MS);
        assert_eq!(tickets[0].rx.try_recv(), Ok(approve));
        assert_eq!(tickets[2].rx.try_recv(), Ok(approve));
        let mut later = center.request(&build, "//p:later".into(), Vec::new());
        assert_eq!(later.rx.try_recv(), Ok(approve), "decided as it arrives");
        assert!(center.queue().is_empty(), "never queued");
        let f = frame(&mut v, next + LOCKOUT_MS);
        let mark = if approve {
            "✓ approved //p:a"
        } else {
            "✗ rejected //p:a"
        };
        assert!(f[2].contains(mark), "{f:#?}");

        // Nothing left: back to the dashboard it was opened from.
        v.advance(next + LOCKOUT_MS + FLASH_MS);
        assert!(!v.in_approval_view() && v.full_screen() && v.target.is_none());
        let f = frame(&mut v, next + LOCKOUT_MS + FLASH_MS);
        assert!(f[0].contains(indicator), "the title row: {f:#?}");
        assert!(
            !f.iter().any(|r| r.contains("awaits approval")),
            "no ✦ row left: {f:#?}"
        );
        v.back_to_main();
        let line = texts(&v.render("⠋", T0 + 5_000, COLS, 1));
        assert_eq!(line.len(), 1, "no prompt row: {line:#?}");
        assert!(line[0].contains(indicator), "the line: {line:#?}");
    }
}

/// Hostile text drawn as a notice leaves no control character in any cell
/// and no row wider than the screen.
#[test]
fn control_bytes_never_reach_terminal_notice() {
    let long = "z".repeat(1 << 20);
    let cases: Vec<(&str, String, Option<&str>)> = vec![
        ("empty", String::new(), None),
        ("blank lines", "\n\n\n".into(), None),
        ("no newline", "last".into(), Some("last")),
        ("crlf", "one\r\ntwo\r\n".into(), Some("two")),
        ("cr progress", "10%\r20%\r30%\n".into(), Some("30%")),
        (
            "modes",
            "a\x1b[?1049lb\x1b[?1003hc\x1b[2Jd\n".into(),
            Some("abcd"),
        ),
        (
            "osc",
            "\x1b]8;;http://x\x07link\x1b]8;;\x07 \x1b]52;c;Zm9v\x07ok\n".into(),
            Some("link ok"),
        ),
        ("lone csi", "x\u{9b}y\n".into(), None),
        ("invalid utf8", "a\u{fffd}b\n".into(), Some("a\u{fffd}b")),
        ("nul", "a\0b\n".into(), Some("ab")),
        ("tabs", "a\tb\n".into(), Some("a       b")),
        ("long line", long, None),
        ("wide", "日本語 e\u{301}\n".into(), Some("日本語 e\u{301}")),
    ];
    let cols: u16 = 40;
    for (name, content, want) in cases {
        let home = tempfile::tempdir().expect("tempdir");
        let center = ApprovalCenter::new();
        let _t = center.request(
            &center.build(),
            "//p:gate".into(),
            vec![notice(home.path(), "plan", &content)],
        );
        let mut v = with_store(view(&center), home.path());
        assert!(v.approval_open());
        let lines = settled(&mut v, T0, cols, ROWS);
        for line in &lines {
            for span in &line.spans {
                assert!(
                    !span.content.chars().any(char::is_control),
                    "{name}: {:?}",
                    span.content
                );
            }
            assert!(line.width() <= usize::from(cols), "{name}: {line:?}");
        }
        let drawn = texts(&lines).join("\n");
        assert!(!drawn.contains("notice unavailable"), "{name}: {drawn}");
        if let Some(want) = want {
            assert!(drawn.contains(want), "{name}: {want:?} in\n{drawn}");
        }
    }
}

/// No screen shows a path into heph's home. A notice that names the home
/// shows it redacted, and a notice whose source is gone reads "notice
/// unavailable". The view, the prompt row and the line never show a notice's
/// path.
#[test]
fn no_home_path_on_any_screen_approval_view() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().display().to_string();
    let center = ApprovalCenter::new();
    let build = center.build();
    let text = format!("writes {home_str}/cache/out and nothing else");
    let gone = notice(home.path(), "changelog", "deleted below");
    std::fs::remove_file(test_store::file(home.path(), "changelog")).expect("remove a source");
    let _t = center.request(
        &build,
        "//p:gate".into(),
        vec![notice(home.path(), "plan", &text), gone],
    );
    let mut v = with_store(view(&center), home.path())
        .with_redact(crate::tui::text::Redact::heph_home(home.path()));
    let line = texts(&v.render("⠋", T0, COLS, 2)).join("\n");
    assert!(!line.contains(&home_str), "{line}");
    assert!(v.approval_open());
    let plan = texts(&settled(&mut v, T0, COLS, ROWS)).join("\n");
    assert!(!plan.contains(&home_str), "{plan}");
    assert!(
        plan.contains(&format!(
            "writes {}/cache/out",
            crate::tui::text::HOME_TOKEN
        )),
        "{plan}"
    );
    v.tab(true);
    let changelog = texts(&settled(&mut v, T0, COLS, ROWS)).join("\n");
    assert!(changelog.contains("notice unavailable"), "{changelog}");
    assert!(!changelog.contains(&home_str), "{changelog}");
}

/// On a narrow or short terminal the approval view is still exactly `rows`
/// lines, none wider than `cols`, with its hint row last. The breadcrumb and
/// the notice tabs stay clickable while the tab row is drawn.
#[test]
fn approval_view_narrow_and_short() {
    use crate::tui::dashboard::approval::ApprovalClick;
    let home = tempfile::tempdir().expect("tempdir");
    let center = ApprovalCenter::new();
    let build = center.build();
    let _t = center.request(
        &build,
        "//p:gate".into(),
        vec![
            notice(home.path(), "plan", "the plan"),
            notice(home.path(), "changelog", "the changes"),
        ],
    );
    let mut v = with_store(view(&center), home.path());
    assert!(v.approval_open());
    for (cols, rows) in [
        (120, 30),
        (40, 8),
        (20, 6),
        (12, 4),
        (8, 3),
        (20, 2),
        (20, 1),
        (20, 0),
    ] {
        let f = texts(&settled(&mut v, T0, cols, rows));
        assert_eq!(f.len(), usize::from(rows), "{cols}x{rows}: {f:#?}");
        for l in &f {
            assert!(
                crate::tui::text::width(l) <= usize::from(cols),
                "{cols}x{rows}: {l:?}"
            );
        }
        if rows > 0 {
            let hint = f.last().map(String::as_str).unwrap_or_default();
            assert!(
                hint.starts_with("  ") && !hint.trim().is_empty(),
                "{cols}x{rows}: {f:#?}"
            );
        }
        let screen = v.approval.as_mut().expect("open");
        if rows >= 4 {
            assert!(f[2].starts_with(" ◂"), "{cols}x{rows}: {f:#?}");
            assert_eq!(screen.click(1, 2), ApprovalClick::Back, "{cols}x{rows}");
        } else {
            assert_eq!(screen.click(1, 2), ApprovalClick::Nothing, "{cols}x{rows}");
        }
    }
}

/// A drag in the notice can select all of it: the view hands over every
/// wrapped row, and which one is on top, with a wrapped line's rows joined.
/// Off the notice it hands over nothing. A notice that the drag scrolled
/// stays where the drag left it.
#[test]
fn a_drag_in_the_notice_selects_all_of_it() {
    use ratatui::layout::Position;
    let home = tempfile::tempdir().expect("tempdir");
    let center = ApprovalCenter::new();
    let mut content: String = (1..=40).map(|i| format!("line{i}\n")).collect();
    content.push_str(&"x".repeat(50));
    content.push('\n');
    let _t = center.request(
        &center.build(),
        "//p:gate".into(),
        vec![notice(home.path(), "plan", &content)],
    );
    let mut v = with_store(view(&center), home.path());
    assert!(v.approval_open());
    let cols: u16 = 40;
    let lines = settled(&mut v, T0, cols, ROWS);
    let body_top = texts(&lines)
        .iter()
        .position(|r| r.trim() == "line1")
        .expect("the notice on screen");
    let row = u16::try_from(body_top).expect("a screen row");
    let doc = v
        .selection_doc(Position::new(5, row))
        .expect("a doc in the notice");
    assert_eq!(doc.area.y, row);
    assert_eq!(doc.text_left, 2, "past the indent");
    assert_eq!(doc.top, 0);
    // Fifty x's at 38 columns: two rows, the first going on in the second.
    assert_eq!(doc.rows.len(), 40 + 2);
    let joined: Vec<bool> = doc.rows[39..].iter().map(|r| r.joined).collect();
    assert_eq!(joined, [false, true, false]);
    assert_eq!(doc.rows[0].line.to_string(), "  line1");
    assert!(
        v.selection_doc(Position::new(5, 0)).is_none(),
        "the header is not the notice"
    );
    v.selection_scrolled(10);
    let lines = v.render_full(T0, cols, ROWS);
    assert_eq!(texts(&lines)[body_top].trim(), "line11");
}

/// A drag's scroll applies only to the notice it selected in. The request on
/// screen can be decided, here or elsewhere, while the button is held. The
/// next one then opens at its top, not where the drag left the last.
#[test]
fn a_drags_scroll_stays_with_the_notice_it_came_from() {
    use ratatui::layout::Position;
    let home = tempfile::tempdir().expect("tempdir");
    let center = ApprovalCenter::new();
    let content: String = (1..=40).map(|i| format!("line{i}\n")).collect();
    let mut tickets: Vec<ApprovalTicket> = ["//p:a", "//p:b"]
        .into_iter()
        .map(|addr| {
            center.request(
                &center.build(),
                addr.into(),
                vec![notice(home.path(), "plan", &content)],
            )
        })
        .collect();
    let mut v = with_store(view(&center), home.path());
    assert!(v.approval_open());
    let lines = settled(&mut v, T0, COLS, ROWS);
    let row = texts(&lines)
        .iter()
        .position(|r| r.trim() == "line1")
        .expect("the notice on screen");
    let row = u16::try_from(row).expect("a screen row");
    assert!(v.selection_doc(Position::new(5, row)).is_some());
    // The drag is held while //p:a is decided and //p:b comes up, read.
    v.approval_decide(Decide::Approve, T0 + LOCKOUT_MS);
    assert_eq!(tickets[0].rx.try_recv(), Ok(true));
    let next = T0 + LOCKOUT_MS + FLASH_MS;
    v.advance(next);
    let lines = settled(&mut v, next, COLS, ROWS);
    assert!(
        texts(&lines).iter().any(|r| r.contains("//p:b")),
        "{:#?}",
        texts(&lines)
    );
    v.selection_scrolled(10);
    let f = frame(&mut v, next);
    assert_eq!(f[usize::from(row)].trim(), "line1", "{f:#?}");
    assert!(pending(&mut tickets[1]));
}

/// A decided request stays on the Approvals tab, in the run's own view and in a
/// viewer's. Enter opens it with its saved notice, also when the store no longer
/// has the source. No key decides there, a new request does not take the screen,
/// and All does not lead with it.
#[test]
fn a_decided_request_can_be_opened_again() {
    use crate::tui::session::approvals::notice_file;
    use crate::tui::session::{SessionFeed, SessionId, SessionRecord, SessionRecordKind};

    let home = tempfile::tempdir().expect("tempdir");
    let center = ApprovalCenter::new();
    let build = center.build();
    let plan = notice(home.path(), "plan", "drop the table");
    let t = center.request(&build, "//p:gate".into(), vec![plan]);
    center
        .respond(t.seq, true, vec!["plan".into()])
        .expect("pending");

    // The viewer folds the records that the session would hold.
    let feed = SessionFeed::default();
    let history = center.history();
    let entry = &history.entries()[0];
    let (at_ms, decided) = entry.decided.clone().expect("decided");
    for (at, kind) in [
        (
            entry.requested_unix_ms,
            SessionRecordKind::ApprovalRequested(Box::new(entry.request.clone())),
        ),
        (at_ms, SessionRecordKind::ApprovalDecided(Box::new(decided))),
    ] {
        drop(feed.route(SessionRecord::session(at, kind)));
    }
    let session = tempfile::tempdir().expect("tempdir");
    std::fs::write(session.path().join(notice_file(t.seq, 0)), "drop the table").expect("save");
    std::fs::remove_file(test_store::file(home.path(), "plan")).expect("remove the source");
    let attached = TuiProgressView::new("heph r build //p:...")
        .attached(SessionId::new(T0, 7), feed, || {})
        .with_saved_notices(session.path().to_path_buf());

    for (name, mut v, text) in [
        (
            "live",
            with_store(view(&center), home.path()),
            "notice unavailable",
        ),
        ("attached", attached, "drop the table"),
    ] {
        v.apply(&at(T0, start("//p:gate")));
        v.dashboard_open = true;
        let all = frame(&mut v, T0).join("\n");
        assert!(
            !all.contains("approved"),
            "{name}: All does not lead with a decided request\n{all}"
        );
        assert!(
            all.contains("Approvals 0"),
            "{name}: none is pending\n{all}"
        );

        v.tab(true);
        assert_eq!(v.list.tab(), Tab::Approvals, "{name}");
        let rows = frame(&mut v, T0).join("\n");
        assert!(
            rows.contains("approved") && rows.contains("by key (y) · notices: plan"),
            "{name}:\n{rows}"
        );

        v.open_selected(false);
        assert!(v.in_approval_view(), "{name}");
        let shown = texts(&settled(&mut v, T0, COLS, ROWS)).join("\n");
        assert!(shown.contains(text), "{name}:\n{shown}");
        assert!(shown.contains("✓ approved by key (y)"), "{name}:\n{shown}");
        assert!(shown.contains("over · read only"), "{name}:\n{shown}");

        let mut new = center.request(&build, "//p:next".into(), Vec::new());
        v.advance(T0 + 60_000);
        for decide in [Decide::Approve, Decide::ApproveAll, Decide::RejectAll] {
            v.approval_decide(decide, T0 + 60_000);
        }
        assert!(pending(&mut new), "{name}: no key decides here");
        assert!(center.standing().is_none(), "{name}");
        let still = frame(&mut v, T0 + 60_000).join("\n");
        assert!(still.contains("✓ approved by key (y)"), "{name}:\n{still}");
        v.back_to_main();
        assert!(!v.in_approval_view(), "{name}");
        center.respond(new.seq, false, Vec::new()).expect("pending");
    }
}

/// A viewer of a session whose process died while a request waited. The request
/// is over: nothing asks for approval anymore, its row says that it was not
/// decided and shows no wait, and Enter opens it read-only.
#[test]
fn a_request_of_a_dead_process_is_over() {
    use crate::tui::session::{
        EndKind, SessionEnd, SessionFeed, SessionId, SessionRecord, SessionRecordKind,
    };

    let center = ApprovalCenter::new();
    let build = center.build();
    let _waits = center.request(&build, "//p:gate".into(), Vec::new());
    let feed = SessionFeed::default();
    let request = center.history().entries()[0].request.clone();
    for kind in [
        SessionRecordKind::ApprovalRequested(Box::new(request)),
        SessionRecordKind::Approval {
            prompt: center.prompt().map(Box::new),
            standing: None,
        },
    ] {
        drop(feed.route(SessionRecord::session(T0, kind)));
    }
    let mut v = TuiProgressView::new("heph r build //p:...").attached(
        SessionId::new(T0, 7),
        feed.clone(),
        || {},
    );
    v.apply(&at(T0, start("//p:gate")));
    v.dashboard_open = true;
    let live = frame(&mut v, T0).join("\n");
    assert!(live.contains("awaits approval"), "{live}");

    feed.set_ended(SessionEnd {
        kind: EndKind::Lost,
        at_ms: T0,
    });
    let all = frame(&mut v, T0).join("\n");
    assert!(!all.contains("awaits approval"), "{all}");
    v.tab(true);
    assert_eq!(v.list.tab(), Tab::Approvals);
    let rows = frame(&mut v, T0);
    let row = rows
        .iter()
        .find(|r| r.contains("//p:gate"))
        .expect("the request's row");
    assert!(row.contains("– //p:gate"), "{row}");
    assert!(row.trim_end().ends_with("not decided"), "no wait: {row}");
    v.open_selected(false);
    let shown = frame(&mut v, T0).join("\n");
    assert!(shown.contains("over · read only"), "{shown}");
}

/// The rows of decided requests follow what they are made from: a target that the
/// dashboard learns about later, a new request of the same target, and its end.
/// The Approvals tab is there on every other tab as soon as it has a row.
#[test]
fn decided_rows_follow_every_change() {
    let center = ApprovalCenter::new();
    let build = center.build();
    let mut v = view(&center);
    v.dashboard_open = true;
    let first = center.request(&build, "//p:gate".into(), Vec::new());
    center
        .respond(first.seq, true, Vec::new())
        .expect("pending");
    drop(frame(&mut v, T0));
    assert!(!v.list.has_approvals(), "the dashboard has no such target");

    v.apply(&at(T0, start("//p:gate")));
    drop(frame(&mut v, T0));
    assert!(v.list.has_approvals(), "a row, with All on screen");
    v.tab(true);
    let rows = frame(&mut v, T0).join("\n");
    assert!(rows.contains("approved"), "{rows}");

    let again = center.request(&build, "//p:gate".into(), Vec::new());
    let rows = frame(&mut v, T0).join("\n");
    assert!(
        rows.contains("awaits approval") && !rows.contains("approved"),
        "the pending request is the target's row:\n{rows}"
    );
    center
        .respond(again.seq, false, Vec::new())
        .expect("pending");
    let rows = frame(&mut v, T0).join("\n");
    assert!(
        rows.contains("rejected") && !rows.contains("approved"),
        "the newest request is the target's row:\n{rows}"
    );
}

/// A notice is read from the session when it saved one, and from the store when
/// the file is missing.
#[test]
fn a_notice_missing_from_the_session_is_read_from_the_store() {
    use crate::tui::dashboard::approval::NoticeStore;
    use crate::tui::session::{SavedNotices, approvals::notice_file};

    let (home, session) = (
        tempfile::tempdir().expect("tempdir"),
        tempfile::tempdir().expect("tempdir"),
    );
    let kept = notice(home.path(), "plan", "from the store");
    std::fs::write(session.path().join(notice_file(1, 0)), "saved").expect("save");
    let store = NoticeStore::saved_first(
        SavedNotices::Dir(session.path().to_path_buf()),
        Some(NoticeStore::new(
            test_store::roots(home.path()),
            test_store::read,
        )),
    );
    assert_eq!(store.read(1, 0, &kept.sources).as_deref(), Some("saved"));
    assert_eq!(
        store.read(2, 0, &kept.sources).as_deref(),
        Some("from the store")
    );
    assert_eq!(store.read(2, 0, &[]), None);
}
