//! Which errors keep their type on the other side, which become text, and how much of a text is kept.

use super::super::tests::full;
use super::*;
use crate::agree::Switch;
use crate::feature::Features;
use crate::limits::ERROR_FRAMES_MAX;
use crate::session::error::{read, to_message, write};
use hcore::hmemoizer::nest;
use hplugin::diagnostic::{Stage, find_diagnostic};
use std::sync::Arc;

fn on() -> Features {
    Features::new(features::ALL, |_| None)
}

fn message(error: &anyhow::Error) -> pb::Error {
    to_message(error, &on())
}

fn cross(error: &anyhow::Error) -> anyhow::Error {
    read::<pb::Error>(&write::<pb::Error>(error, &on()), &on())
}

/// `error` as heph gets it back after a plugin passed it on.
fn there_and_back(error: &anyhow::Error) -> anyhow::Error {
    cross(&cross(error))
}

/// When heph has refused one plugin's target, it does not blame another plugin for the same feature.
/// The other plugin gets the error with the feature in it.
#[test]
fn a_refused_target_is_said_of_its_own_plugin() {
    let feature = &features::RUN_ATTACHED;
    let error = anyhow::Error::msg(absent(feature, Why::Predates)).context("a field");
    let lacks = lacking(&error).expect("a feature");
    let id = crate::agree::PluginId {
        name: "go".into(),
        ..Default::default()
    };
    let refused = id.target_lacks("//a:b", lacks);
    let message = refused.message.clone();
    let refused = anyhow::Error::new(refused);
    assert_eq!(lacking(&refused), None);

    let back = there_and_back(&refused);
    assert_eq!(chain(&back), [message]);
    let missing = find::<MissingFeature>(&back).expect("typed");
    assert_eq!(missing.feature, feature.name);
    assert_eq!(missing.lacks, Some(Side::Heph));
}

/// A plugin can report a missing feature itself, with its own text around the error. The feature can
/// be one that this heph does not know.
#[test]
fn a_feature_that_a_plugin_misses_is_said_of_its_target() {
    let id = crate::agree::PluginId {
        name: "go".into(),
        version: Some("1.4.0".into()),
        ..Default::default()
    };
    let known = features::RUN_ATTACHED.name;
    for (feature, lacks, message, reason, says) in [
        (
            known,
            Some(Side::Heph),
            None,
            Reason::HephLacksFeature,
            "this heph is older than `run.attached`: a target cannot be started in the caller's \
             place, with its terminal, arguments and environment; upgrade heph",
        ),
        (
            "of.tomorrow",
            Some(Side::Heph),
            None,
            Reason::HephLacksFeature,
            "this heph has no `of.tomorrow`",
        ),
        (
            "of.tomorrow",
            Some(Side::Plugin),
            Some("I was built without it.\u{1b}[2J"),
            Reason::PluginLacksFeature,
            "I was built without it.\\x1b[2J",
        ),
        (
            "of.tomorrow",
            None,
            None,
            Reason::HostLacksFeature,
            "the plugin's connection cannot carry `of.tomorrow`",
        ),
    ] {
        let missing = MissingFeature {
            feature: feature.into(),
            lacks,
            message: message.map(str::to_owned),
        };
        let alone = cross(&anyhow::Error::new(missing.clone()));
        assert!(without_missing(alone).is_none(), "{feature}");
        let said = cross(&anyhow::Error::new(missing).context("starting it"));
        let lacking = lacking(&said).expect("it says so");
        // The text about the feature is shown once, above the plugin's own text.
        let rest = without_missing(said).expect("the plugin's words");
        assert_eq!(chain(&rest), ["starting it"]);
        let refused = id.target_lacks("//a:b", lacking);
        assert_eq!(
            refused.message,
            format!("//a:b: plugin \"go\" 1.4.0: {says}.")
        );
        assert_eq!((&*refused.feature, refused.reason), (feature, reason));
        assert_eq!(refused.upgrade, lacks);
    }
}

fn received(typed: impl Into<Typed>) -> anyhow::Error {
    let error = pb::Error {
        typed: Some(typed.into()),
        ..Default::default()
    };
    crate::session::error::from_message(error, &on())
}

fn addr(s: &str) -> Addr {
    hmodel::htaddr::parse_addr(s).expect("an address")
}

fn ring() -> CycleError {
    CycleError {
        path: vec![addr("//p:a"), addr("//p:b@k=v"), addr("//p:a")],
    }
}

fn exited() -> ProcessFailed {
    ProcessFailed::new("exit status: 3", Some(Exit::Code(3)))
}

fn many(members: Vec<anyhow::Error>) -> anyhow::Error {
    MultiError(members).into()
}

fn known() -> &'static feature::Feature {
    features::ALL.first().expect("number 1 has features")
}

/// Everything that the engine reads from an error.
#[derive(Debug, PartialEq)]
struct Facts {
    cancelled: bool,
    only_cycles: bool,
    cycle: Option<Vec<Addr>>,
    diagnostic: Option<Diagnostic>,
    exit: Option<Exit>,
}

fn facts(error: &anyhow::Error) -> Facts {
    Facts {
        cancelled: is_cancelled(error),
        only_cycles: hcore::hmemoizer::only::<CycleError>(error),
        cycle: find::<CycleError>(error).map(|c| c.path.clone()),
        diagnostic: find_diagnostic(error).cloned(),
        exit: process_exit(error),
    }
}

fn chain(error: &anyhow::Error) -> Vec<String> {
    let text = |f: &ErrorFrame<'_>| f.error().to_string();
    frames(error).iter().map(text).collect()
}

/// `typed` with texts above and below it. Some of them are empty, and some look like two texts.
fn around<E: std::fmt::Display + std::fmt::Debug + Send + Sync + 'static>(
    typed: E,
) -> anyhow::Error {
    let causes = anyhow::anyhow!("io: refused").context("");
    causes.context(typed).context("").context("a: b")
}

/// `typed` in every way that heph holds an error: alone, under other texts, and shared by a memoizer.
fn holding<E: StdError + Clone + Send + Sync + 'static>(typed: &E) -> Vec<anyhow::Error> {
    let alone = || anyhow::Error::new(typed.clone());
    vec![
        alone(),
        alone().context("outer"),
        around(typed.clone()),
        nest(alone()),
        nest(around(typed.clone())).context("outer"),
        nest(nest(around(typed.clone())).context("between")).context("outer"),
    ]
}

/// After two crossings, the error has the same texts, and the engine reads the same facts from it.
#[track_caller]
fn comes_back(error: &anyhow::Error) {
    let back = there_and_back(error);
    assert_eq!(facts(&back), facts(error), "{error:#}");
    assert_eq!(chain(&back), chain(error));
}

#[test]
fn a_cancel_comes_back() {
    for error in holding(&CancelledError) {
        assert!(is_cancelled(&error));
        comes_back(&error);
    }
}

#[test]
fn a_cycle_comes_back_with_its_path() {
    let through = CycleError::through(addr("//p:a"));
    for cycle in [ring(), through, UNNAMED.clone()] {
        for error in holding(&cycle) {
            assert_eq!(facts(&error).cycle.as_ref(), Some(&cycle.path));
            comes_back(&error);
        }
    }
}

#[test]
fn a_diagnostic_comes_back() {
    for error in holding(&full()) {
        assert_eq!(facts(&error).diagnostic, Some(full()));
        comes_back(&error);
    }
}

#[test]
fn an_exit_comes_back() {
    let signal = ProcessFailed::new("signal: 9 (SIGKILL)", Some(Exit::Signal(9)));
    for failed in [exited(), signal] {
        for error in holding(&failed) {
            assert_eq!(facts(&error).exit, failed.exit);
            comes_back(&error);
            let back = there_and_back(&error);
            let back = find::<ProcessFailed>(&back).expect("a process failed");
            assert_eq!((&back.status, back.exit), (&failed.status, failed.exit));
        }
    }
    let worded = RemoteProcessFailed::new("line\n\tline: it failed".into(), Exit::Code(2));
    for error in holding(&worded) {
        assert_eq!(facts(&error).exit, Some(Exit::Code(2)));
        comes_back(&error);
    }
    for error in holding(&ProcessFailed::new("no such program", None)) {
        comes_back(&error);
        assert!(find::<ProcessFailed>(&there_and_back(&error)).is_some());
    }
    // heph finds the first known exit in the chain.
    comes_back(&anyhow::Error::new(exited()).context(ProcessFailed::new("gone", None)));
}

#[test]
fn an_error_of_no_type_is_its_texts() {
    let error = around("typed");
    assert_eq!(message(&error).typed, None);
    comes_back(&error);
    comes_back(&nest(error).context("outer"));
}

/// An aggregate crosses as one text. The engine still reads the same facts from it.
#[test]
fn an_aggregate_is_what_all_its_members_are() {
    let other = || anyhow::anyhow!("boom");
    let cancel = || anyhow::Error::new(CancelledError).context("waiting");
    let cycle = || nest(anyhow::Error::new(ring())).context("reading");
    let cases = [
        (many(vec![cancel(), nest(cancel())]), Some("cancelled")),
        (
            many(vec![many(vec![cancel()]), cancel()]),
            Some("cancelled"),
        ),
        (
            many(vec![cycle(), CycleError::through(addr("//p:c")).into()]),
            Some("cyclic dependency detected: //p:a → //p:b@k=v → //p:a"),
        ),
        // One real failure among the members makes the whole aggregate a failure.
        (many(vec![cancel(), other()]), None),
        (many(vec![anyhow::Error::new(full()), other()]), None),
        (many(vec![other(), exited().into(), other()]), None),
        (many(vec![other(), other()]), None),
        (many(Vec::new()), None),
    ];
    for (error, sum) in cases {
        let error = nest(error).context("fan-out");
        let back = there_and_back(&error);
        assert_eq!(facts(&back), facts(&error), "{error:#}");
        let mut texts = chain(&error);
        texts.extend(sum.map(str::to_owned));
        assert_eq!(chain(&back), texts);
    }
}

/// This is the one fact that is lost. The schema has one arm for a whole error, and calling the error
/// a cycle would hide the other failure.
#[test]
fn a_cycle_beside_another_failure_is_text() {
    let error = many(vec![ring().into(), anyhow::anyhow!("boom")]);
    assert_eq!(message(&error).typed, None);
    assert_eq!(chain(&there_and_back(&error)), chain(&error));
    assert!(find::<CycleError>(&error).is_some());
    assert!(find::<CycleError>(&there_and_back(&error)).is_none());
}

/// The error of a plugin that waits for itself has no address. The address of the call is the best
/// one that heph has.
#[test]
fn a_refused_wait_is_a_cycle_through_what_was_asked() {
    let error = anyhow::Error::new(WaitCycle).context("in get");
    let back = cross(&error);
    assert_eq!(facts(&back).cycle, Some(Vec::new()));
    let target = addr("//p:t");
    let back = failed_call(back, Stage::Spec, "p", Some(&target));
    assert_eq!(
        format!("{back:#}"),
        "in get: cyclic dependency detected through //p:t"
    );
    let named = failed_call(cross(&ring().into()), Stage::Spec, "p", Some(&target));
    assert_eq!(facts(&named).cycle, Some(ring().path));
    let of_no_target = failed_call(cross(&error), Stage::Spec, "p", None);
    assert_eq!(facts(&of_no_target).cycle, Some(Vec::new()));
}

#[test]
fn heph_says_which_plugin_failed_and_at_which_stage() {
    for error in holding(&full()) {
        let error = failed_call(cross(&error), Stage::Parse, "loaded", None);
        let d = find_diagnostic(&error).expect("has one");
        assert_eq!(
            (d.stage, d.plugin.as_deref()),
            (Stage::Parse, Some("loaded"))
        );
    }
}

/// heph fails a plugin's call with its own diagnostic, and the plugin then fails with that error.
#[test]
fn hephs_diagnostic_is_never_shown_as_a_plugins() {
    let handed_on = |error: &anyhow::Error| {
        let plugin = read::<pb::Error>(&write_from_heph(error, &on()), &on());
        let plugin = plugin.context("the plugin's words");
        failed_call(cross(&plugin), Stage::Parse, "p", None)
    };
    for error in holding(&full()) {
        let shown = handed_on(&error);
        assert_eq!(find_diagnostic(&shown), None);
        let mut texts = vec!["the plugin's words".to_owned()];
        texts.extend(chain(&error));
        assert_eq!(chain(&shown), texts);
    }
    // Every other typed error of heph's keeps its type, also below a diagnostic.
    let mut others = holding(&CancelledError);
    others.extend(holding(&ring()));
    others.extend(holding(&exited()));
    others.push(around(absent(known(), Why::Predates)));
    for error in others {
        let sent = error_from_heph(&error, &on(), None);
        assert_eq!(sent, message(&error));
        let below = error_from_heph(&error.context(full()), &on(), None);
        assert_eq!(below.typed, sent.typed);
    }
}

const SECRET: &str = "tok-0123456789";

fn blanked(error: &anyhow::Error) -> pb::Error {
    let blank = |text: &mut String| *text = text.replace(SECRET, "[redacted]");
    error_from_heph(error, &on(), Some(&blank))
}

/// The secret is in a text above the typed error, in its own text and in one below it, also in an
/// error that a memoizer shares. Blanking changes nothing else: the engine reads the same facts, and
/// every other text stays.
#[test]
fn a_blanked_error_is_still_what_it_was() {
    let failed = ProcessFailed::new(format!("exit status: 3 of {SECRET}"), Some(Exit::Code(3)));
    let reworded = MissingFeature {
        feature: known().name.to_owned(),
        lacks: None,
        message: Some(format!("no way for {SECRET}")),
    };
    let around = |typed: anyhow::Error| {
        let texts = format!("reading //p:a in /x with {SECRET}");
        nest(typed.context(texts)).context(format!("outer {SECRET}"))
    };
    let below = || anyhow::anyhow!("io: {SECRET}");
    for error in [
        around(below().context(CancelledError)),
        around(below().context(ring())),
        around(below().context(failed)),
        around(below().context(reworded)),
        around(below()),
    ] {
        let sent = blanked(&error);
        let has = format!("{sent:?}");
        assert!(!has.contains(SECRET), "{has}");
        let back = read::<pb::Error>(&sent.encode_to_vec(), &on());
        assert_eq!(facts(&back), facts(&error));
        let texts = chain(&error).into_iter();
        let texts: Vec<_> = texts.map(|t| t.replace(SECRET, "[redacted]")).collect();
        assert_eq!(chain(&back), texts);
        let missing = |error: &anyhow::Error| Some(find::<MissingFeature>(error)?.feature.clone());
        assert_eq!(missing(&back), missing(&error));
    }
}

/// The middle of a long text is cut out. If the cut came first and went through a secret, half of the
/// secret would stay.
#[test]
fn a_secret_is_blanked_before_the_cut() {
    let half = (ERROR_TEXT_MAX_BYTES - "…".len()) / 2;
    for at in half - SECRET.len()..=half {
        let text = format!("{}{SECRET}{}", "x".repeat(at), "y".repeat(half * 2));
        let sent = blanked(&anyhow::Error::msg(text));
        let [text] = &*sent.frames else {
            panic!("{} texts", sent.frames.len());
        };
        assert!(text.len() <= ERROR_TEXT_MAX_BYTES, "{at}");
        assert!(!text.contains("tok"), "{at}");
    }
}

/// A plugin looks the feature up by this name, so the name stays even if it contains a secret.
#[test]
fn a_features_name_is_not_blanked() {
    let error = anyhow::Error::msg(absent(known(), Why::Predates));
    let blank = |text: &mut String| *text = "gone".to_owned();
    let sent = error_from_heph(&error, &on(), Some(&blank));
    let Some(Typed::Absent(sent)) = sent.typed else {
        panic!("{sent:?}");
    };
    assert_eq!(sent.feature.as_deref(), Some(known().name));
    assert_eq!(sent.message.as_deref(), Some("gone"));
}

#[test]
fn a_target_that_was_stopped_is_a_cancel() {
    let failure = TargetFailure::new(addr("//p:t"));
    let mut record = (*failure.record).clone();
    record.cancelled = true;
    let failure = failure.with_record(Arc::new(record));
    let error = anyhow::Error::new(failure).context("building");
    assert!(is_cancelled(&error));
    let back = there_and_back(&error);
    assert!(is_cancelled(&back));
    let texts = chain(&back);
    assert_eq!(texts.get(..2), chain(&error).get(..2));
    assert_eq!(texts.get(2).map(String::as_str), Some("cancelled"));
}

#[test]
fn a_missing_feature_comes_back_whether_it_is_known_or_not() {
    let feature = known();
    for why in [Why::Predates, Why::HostCannotCarry] {
        let refused = absent(feature, why);
        let error = around(refused);
        let back = there_and_back(&error);
        assert_eq!(chain(&back), chain(&error));
        let missing = MissingFeature {
            feature: feature.name.to_owned(),
            lacks: matches!(why, Why::Predates).then_some(feature.side),
            message: Some(refused.to_string()),
        };
        assert_eq!(find::<MissingFeature>(&back), Some(&missing));
        // A reader that knows the feature writes the same text itself.
        let unworded = MissingFeature {
            message: None,
            ..missing
        };
        assert_eq!(unworded.to_string(), refused.to_string());
    }
    for (lacks, message, says) in [
        (Some(Side::Heph), None, "this heph has no `plugin.later`"),
        (Some(Side::Plugin), None, "the plugin has no `plugin.later`"),
        (
            None,
            None,
            "the plugin's connection cannot carry `plugin.later`",
        ),
        (Some(Side::Heph), Some("upgrade heph"), "upgrade heph"),
    ] {
        let newer = MissingFeature {
            feature: "plugin.later".into(),
            lacks,
            message: message.map(str::to_owned),
        };
        assert_eq!(newer.to_string(), says);
        let back = there_and_back(&around(newer.clone()));
        assert_eq!(find::<MissingFeature>(&back), Some(&newer));
    }
    for (why, lacks) in [
        (Why::OtherPredates, feature.side.other()),
        (Why::LeftOut, feature.side),
    ] {
        let error = around(absent(feature, why));
        let back = there_and_back(&error);
        assert_eq!(chain(&back), chain(&error));
        let missing = find::<MissingFeature>(&back).expect("a side lacks it");
        assert_eq!(missing.lacks, Some(lacks), "{why:?}");
    }
    // When neither side is too old for the feature, only the text can say so.
    for why in [
        Why::NotImplemented,
        Why::Differs,
        Why::Switch(Switch::Without),
    ] {
        let error = anyhow::Error::msg(absent(feature, why));
        assert_eq!(message(&error).typed, None);
        assert_eq!(chain(&there_and_back(&error)), chain(&error));
    }
}

#[test]
fn of_several_typed_errors_the_first_in_the_schemas_order_is_sent() {
    let absent = MissingFeature {
        feature: "plugin.later".into(),
        lacks: None,
        message: None,
    };
    let mut error = anyhow::Error::new(ring())
        .context(CancelledError)
        .context(absent)
        .context(full())
        .context(exited());
    let mut sent = Vec::new();
    for _ in 0..5 {
        let typed = message(&error).typed.expect("one of them");
        let below = match &typed {
            Typed::Cycle(_) => "cycle",
            Typed::Cancelled(_) => "cancelled",
            Typed::Absent(_) => "absent",
            Typed::Diagnostic(_) => "diagnostic",
            Typed::ProcessFailed(_) => "process_failed",
        };
        sent.push(below);
        assert_eq!(chain(&cross(&error)), chain(&error), "the others are text");
        error = match below {
            "cycle" => anyhow::anyhow!("x")
                .context(CancelledError)
                .context(MissingFeature {
                    feature: "f".into(),
                    lacks: None,
                    message: None,
                })
                .context(full())
                .context(exited()),
            "cancelled" => anyhow::anyhow!("x")
                .context(MissingFeature {
                    feature: "f".into(),
                    lacks: None,
                    message: None,
                })
                .context(full())
                .context(exited()),
            "absent" => anyhow::anyhow!("x").context(full()).context(exited()),
            _ => anyhow::anyhow!("x").context(exited()),
        };
    }
    let order = [
        "cycle",
        "cancelled",
        "absent",
        "diagnostic",
        "process_failed",
    ];
    assert_eq!(sent, order);
}

#[test]
fn an_arm_that_says_little_is_never_refused() {
    let blank = pb::error::Absent::default();
    assert_eq!(
        received(blank).to_string(),
        "the call failed, and its error says nothing"
    );
    let words = pb::error::Absent {
        message: Some("upgrade".into()),
        ..Default::default()
    };
    assert_eq!(received(words).to_string(), "upgrade");
    let side = pb::error::Absent {
        feature: Some("f".into()),
        lacks: Some(EnumValue::Unknown(9)),
        ..Default::default()
    };
    let side = received(side);
    assert_eq!(find::<MissingFeature>(&side).expect("typed").lacks, None);
    let failed = pb::error::ProcessFailed::default();
    assert_eq!(received(failed).to_string(), "process failed");
    let no_arm = pb::error::ProcessFailed {
        exit: pb::ExitStatus::default().into(),
        message: Some("it failed".into()),
        ..Default::default()
    };
    let no_arm = received(no_arm);
    assert_eq!(
        (no_arm.to_string(), process_exit(&no_arm)),
        ("it failed".into(), None)
    );
    // A diagnostic without a message is sent as its text, not as a typed error.
    let silent = anyhow::Error::new(Diagnostic::new(Stage::Run, "")).context("outer");
    assert_eq!(message(&silent).typed, None);
    assert_eq!(chain(&cross(&silent)), ["outer", ""]);
    // A diagnostic that arrives without a message is dropped. The texts around it stay, because they
    // say what failed.
    for message in [None, Some(" ".to_owned())] {
        let blank = pb::Diagnostic {
            message,
            ..Default::default()
        };
        let error = pb::Error {
            frames: vec!["in get".into(), "reading".into()],
            typed: Some(blank.into()),
            causes: vec!["io".into(), "refused".into()],
            ..Default::default()
        };
        let error = crate::session::error::from_message(error, &on());
        assert_eq!(chain(&error), ["in get", "reading", "io", "refused"]);
        assert_eq!(find_diagnostic(&error), None);
    }
}

/// A path with a gap would name edges that aren't there.
#[test]
fn a_path_that_cannot_be_kept_whole_runs_through_its_first_address() {
    let at = |package: &str, name: &str| pb::Addr {
        package: Some(package.into()),
        name: Some(name.into()),
        ..Default::default()
    };
    let path = |path: Vec<pb::Addr>| {
        let cycle = pb::error::Cycle {
            path,
            ..Default::default()
        };
        facts(&received(cycle)).cycle.expect("a cycle")
    };
    let a = || at("p", "a");
    let first = vec![addr("//p:a")];
    let long = "n".repeat(MESSAGE_CAP);
    let with = |value: &str| pb::Addr {
        args: [("k".to_owned(), value.to_owned())].into(),
        ..a()
    };
    assert_eq!(path(vec![a(), with("v w"), a()]).len(), 3);
    for bad in [
        pb::Addr::default(),
        with("\x1b[2J"),
        with(&long),
        // heph can have a target with this name, but no written address can name it.
        at("p", "not an addr"),
        at("p", "a\x1b]0;x\x07"),
        at("p\nq", "a"),
        at("p/../q", "a"),
        at("p", ""),
        at("p", &long),
    ] {
        assert_eq!(path(vec![a(), bad.clone(), a()]), first, "{bad:?}");
        assert_eq!(path(vec![bad.clone(), a()]), first, "{bad:?}");
        assert_eq!(path(vec![bad]), []);
    }
    assert_eq!(path(vec![a(); ERROR_CYCLE_MAX]).len(), ERROR_CYCLE_MAX);
    assert_eq!(path(vec![a(); ERROR_CYCLE_MAX + 1]), first);
    let wide = at("p", &"n".repeat(MESSAGE_CAP - 1));
    assert_eq!(path(vec![wide; ERROR_CYCLE_MAX]).len(), 1);

    // The sender applies the same rule.
    let ring = CycleError {
        path: vec![addr("//p:a"); ERROR_CYCLE_MAX + 1],
    };
    let Some(Typed::Cycle(sent)) = message(&ring.into()).typed else {
        panic!("no cycle")
    };
    assert_eq!(sent.path, [a()]);
}

#[test]
fn a_typed_text_is_cut_within_no_character() {
    let long = "é".repeat(ERROR_TEXT_MAX_BYTES);
    let worded = RemoteProcessFailed::new(format!("\x1b[2J{long}end"), Exit::Code(1));
    let status = ProcessFailed::new(format!("{long}end"), None);
    let feature = MissingFeature {
        feature: "f".into(),
        lacks: None,
        message: Some(format!("\x1b[2J{long}")),
    };
    let process = "process failed: ".len();
    for (error, most, end) in [
        (anyhow::Error::new(worded), ERROR_TEXT_MAX_BYTES, "éend"),
        (status.into(), ERROR_TEXT_MAX_BYTES + process, "éend"),
        (feature.into(), MESSAGE_CAP, "é…"),
    ] {
        let once = cross(&error.context("around"));
        let text = once.root_cause().to_string();
        assert!(
            text.len() <= most && text.contains("é…"),
            "{} {most}",
            text.len()
        );
        assert!(text.ends_with(end));
        assert!(!text.contains('\x1b'));
        assert_eq!(chain(&cross(&once)), chain(&once), "nothing more is cut");
        assert_eq!(once.to_string(), "around", "a short text keeps all of it");
    }
}

/// The limit of 256 KiB is for the whole error. It includes the texts of the typed error and the names
/// of a cycle's targets.
#[test]
fn all_the_text_of_an_error_is_counted() {
    let text = |bytes| "x".repeat(bytes);
    let frame = 3000;
    let worded = |bytes| pb::error::ProcessFailed {
        message: Some(text(bytes)),
        ..Default::default()
    };
    let path = |targets, bytes| pb::error::Cycle {
        path: vec![
            pb::Addr {
                package: Some(text(bytes)),
                name: Some("n".into()),
                ..Default::default()
            };
            targets
        ],
        ..Default::default()
    };
    let hint = pb::Hint {
        text: Some(text(ERROR_TEXT_MAX_BYTES)),
        ..Default::default()
    };
    let diagnostic = pb::Diagnostic {
        message: Some(text(ERROR_TEXT_MAX_BYTES)),
        hints: vec![hint; 4],
        ..Default::default()
    };
    let bytes = |error: &anyhow::Error| chain(error).concat().len();
    for (typed, frames, kept) in [
        // Only the longest text is cut.
        (Typed::from(worded(ERROR_TEXT_MAX_BYTES)), 3, frame),
        (worded(100).into(), ERROR_FRAMES_MAX, 2000),
        // The path stays whole, and the texts share the room that is left.
        (path(1000, 200).into(), ERROR_FRAMES_MAX, 400),
        // The path is too long and is dropped, so the texts get all the room.
        (path(1000, 2000).into(), 3, frame),
        (diagnostic.into(), 3, frame),
    ] {
        let error = pb::Error {
            frames: vec![text(frame); frames],
            causes: vec![text(frame); frames],
            typed: Some(typed),
            ..Default::default()
        };
        let error = crate::session::error::from_message(error, &on());
        // The arrows that heph draws between the names of a path do not count.
        let drawn = facts(&error).cycle.map_or(0, |path| 100 + 8 * path.len());
        assert!(bytes(&error) <= ERROR_TEXT_MAX_BYTES + drawn);
        let first = chain(&error).first().map_or(0, String::len);
        // The cut is at a character boundary, so it can lose up to 4 more bytes.
        assert!((kept - 4..=frame).contains(&first), "{first} of {kept}");
    }
}

/// An ordinary error can hold the whole output of a compiler.
#[test]
fn a_long_output_arrives_whole() {
    let line = "p/lib.rs:1:2: \terror: expected `é`\n";
    let output = line.repeat(100 * 1024 / line.len() + 1);
    let plain = || anyhow::Error::msg(output.clone()).context("compiling");
    let above = anyhow::Error::new(CancelledError).context(output.clone());
    let below = plain().context(CancelledError);
    for error in [plain(), above, below] {
        assert_eq!(chain(&cross(&error)), chain(&error));
    }
}

/// `error` of a plugin as heph shows it.
fn shown(error: &anyhow::Error) -> String {
    let error = failed_call(cross(error), Stage::Eval, "p", None);
    format!("{error:#}")
}

/// heph shows every text once and in its place, whether it belongs to a typed error or not.
#[test]
fn what_heph_shows_of_a_plugins_error() {
    let diag = || Diagnostic::new(Stage::Eval, "bad option");
    let embeds = format!("wrapping: {}", diag());
    let nested = nest(anyhow::anyhow!("io").context(diag()).context("inner")).context("outer");
    let long = Diagnostic::new(
        Stage::Eval,
        format!("{}\x1b[2J", "m".repeat(3 * MESSAGE_CAP)),
    );
    // The message is cut to 2048 bytes, the `…` included.
    let cut = format!("evaluating p/BUILD: {}…", "m".repeat(2045));
    for (error, says) in [
        (anyhow::anyhow!("boom"), "boom"),
        (
            anyhow::anyhow!("bad option").context("wrapping: bad option"),
            "wrapping: bad option: bad option",
        ),
        (
            anyhow::anyhow!("two\nlines \x1b[2J")
                .context(CancelledError)
                .context("\x07"),
            "\\x07: cancelled: two\nlines \\x1b[2J",
        ),
        (
            anyhow::Error::new(full()).context("evaluating p/BUILD"),
            "evaluating p/BUILD: p/BUILD:4:5: unknown option `dep`",
        ),
        (
            anyhow::Error::new(diag()).context(embeds),
            "wrapping: bad option: bad option",
        ),
        (nested, "outer: inner: bad option: io"),
        (anyhow::Error::new(long).context("evaluating p/BUILD"), &cut),
        (
            anyhow::Error::new(WaitCycle).context("in get"),
            "in get: cyclic dependency detected",
        ),
        (
            anyhow::Error::new(exited()).context("running"),
            "running: process exited with status 3",
        ),
        // An aggregate ends each of its lines itself. The type that all members share follows it.
        (
            many(vec![CancelledError.into(), CancelledError.into()]).context("fan-out"),
            "fan-out: 2 errors:\n  [0] cancelled\n  [1] cancelled\n: cancelled",
        ),
        (
            many(vec![anyhow::Error::new(diag()), anyhow::anyhow!("boom")]),
            "2 errors:\n  [0] bad option\n  [1] boom\n",
        ),
        (
            around(absent(known(), Why::Predates)),
            "a: b: : this heph is older than `artifact.local_path`: a plugin reads artifacts \
             piece by piece instead of opening them on disk; upgrade heph: : io: refused",
        ),
    ] {
        assert_eq!(shown(&error), says);
    }
    for (errors, typed) in [
        (holding(&CancelledError), "cancelled"),
        (
            holding(&ring()),
            "cyclic dependency detected: //p:a → //p:b@k=v → //p:a",
        ),
        (holding(&UNNAMED), "cyclic dependency detected"),
        (holding(&diag()), "bad option"),
        (holding(&exited()), "process exited with status 3"),
    ] {
        let shown: Vec<_> = errors.iter().map(shown).collect();
        assert_eq!(
            shown,
            [
                typed.to_owned(),
                format!("outer: {typed}"),
                format!("a: b: : {typed}: : io: refused"),
                typed.to_owned(),
                format!("outer: a: b: : {typed}: : io: refused"),
                format!("outer: between: a: b: : {typed}: : io: refused"),
            ]
        );
    }
}

#[test]
fn what_heph_shows_of_a_long_error_and_of_a_cycle_without_its_path() {
    let name = "n".repeat(1500);
    let ring = |path: Vec<Addr>| anyhow::Error::new(CycleError { path });
    let wide = addr(&format!("//p:{name}"));
    let is = "cyclic dependency detected";

    // A path of more than 2 KiB is kept: that limit is for a single message.
    assert_eq!(
        shown(&ring(vec![wide.clone(), wide.clone()])),
        format!("{is}: //p:{name} → //p:{name}")
    );
    // A path of more than 1024 addresses is cut to the first one.
    assert_eq!(
        shown(&ring(vec![addr("//p:a"); 1025])),
        "cyclic dependency detected through //p:a"
    );
    // A path with an address that can't be sent is cut to the first one that can.
    let broken = Addr::new("p".into(), String::new(), Default::default());
    assert_eq!(
        shown(&ring(vec![broken.clone(), addr("//p:a"), broken])),
        "cyclic dependency detected through //p:a"
    );
    // An aggregate of nothing but cycles is a cycle.
    assert_eq!(
        shown(&many(vec![
            ring(vec![addr("//p:a")]),
            ring(vec![addr("//p:b")])
        ])),
        "2 errors:\n  [0] cyclic dependency detected through //p:a\n  \
         [1] cyclic dependency detected through //p:b\n: \
         cyclic dependency detected through //p:a"
    );
    // A long text is kept whole, also around a typed error, and its control characters are escaped.
    let text = |start: &str| format!("{start}\n{}end", "l".repeat(2 * MESSAGE_CAP));
    let (long, whole) = (text("start\x1b[2J"), text("start\\x1b[2J"));
    assert_eq!(shown(&anyhow::Error::msg(long.clone())), whole);
    assert_eq!(
        shown(&anyhow::Error::new(CancelledError).context(long)),
        format!("{whole}: cancelled")
    );
    // The chain has 65 errors, and 64 texts are shown. One of the 64 says that 2 errors are left out.
    let deep = (0..64).fold(anyhow::anyhow!("0"), |e, i| e.context(i + 1));
    let mut kept: Vec<_> = (0..=64).rev().map(|i| i.to_string()).collect();
    kept.splice(32..34, ["… 2 more errors …".to_owned()]);
    assert_eq!(shown(&deep), kept.join(": "));
}

/// heph shows a plugin's error on a terminal. No text of any kind of error may send it a control
/// sequence.
#[test]
fn no_text_of_a_plugin_acts_on_the_terminal() {
    const BAD: &str = "a\n\tb \x1b[2J\r\u{7f}\u{85}\u{202e}";
    const SHOWN: &str = "a\n\tb \\x1b[2J\\x0d\\x7f\\u{85}\\u{202e}";
    let bad = || Some(BAD.to_owned());
    let diagnostic = pb::Diagnostic {
        message: bad(),
        ..Default::default()
    };
    let worded = pb::error::ProcessFailed {
        message: bad(),
        ..Default::default()
    };
    let with_exit = pb::error::ProcessFailed {
        exit: exit_to_pb(Exit::Code(1)).into(),
        ..worded.clone()
    };
    let status = pb::error::ProcessFailed {
        status: bad(),
        ..Default::default()
    };
    let absent = pb::error::Absent {
        message: bad(),
        ..Default::default()
    };
    let feature = pb::error::Absent {
        feature: bad(),
        ..Default::default()
    };
    let failed = format!("process failed: {SHOWN}");
    let lacks = format!("the plugin's connection cannot carry `{SHOWN}`");
    let kinds: [(Option<Typed>, &[&str]); 9] = [
        (None, &[]),
        (Some(diagnostic.into()), &[SHOWN]),
        (Some(worded.into()), &[SHOWN]),
        (Some(with_exit.into()), &[SHOWN]),
        (Some(status.into()), &[&failed]),
        (Some(absent.into()), &[SHOWN]),
        (Some(feature.into()), &[&lacks]),
        (Some(pb::error::Cancelled::default().into()), &["cancelled"]),
        (
            Some(pb::error::Cycle::default().into()),
            &["cyclic dependency detected"],
        ),
    ];
    let mut raw = Vec::new();
    for (typed, says) in kinds {
        let error = pb::Error {
            frames: vec![BAD.into()],
            causes: vec![BAD.into()],
            typed,
            ..Default::default()
        };
        let shown = chain(&crate::session::error::from_message(error.clone(), &on()));
        if shown != [&[SHOWN], says, &[SHOWN]].concat() {
            raw.push((error.typed, shown));
        }
    }
    assert!(raw.is_empty(), "{raw:#?}");
}
