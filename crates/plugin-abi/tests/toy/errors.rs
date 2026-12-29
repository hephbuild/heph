//! An error on its way through the toy's `Error`.

use super::crossing::without;
use super::error_message::{Cancelled, Failed, Shared};
use super::{features, pb};
use anyhow::{Context, anyhow};
use buffa::Message as _;
use pb::error::Typed;
use plugin_abi::codec::Message as _;
use plugin_abi::feature::{Absent, Feature, Features, Why};
use plugin_abi::limits::{ERROR_CAUSES_MAX, ERROR_FRAMES_MAX, ERROR_TEXT_MAX_BYTES};
use plugin_abi::session::error::{self, ErrorMessage, Parts, over};
use std::sync::Arc;

fn failed() -> Failed {
    Failed {
        package: "go/x".into(),
        name: "lib".into(),
    }
}

fn absent(feature: &'static Feature, why: Why) -> Absent {
    Absent { feature, why }
}

fn texts(error: &anyhow::Error) -> Vec<String> {
    error.chain().map(ToString::to_string).collect()
}

fn write(error: &anyhow::Error, features: &Features) -> Vec<u8> {
    error::write::<pb::Error>(error, features)
}

fn read(bytes: &[u8]) -> anyhow::Error {
    error::read::<pb::Error>(bytes, &without(&[]))
}

fn message(error: &anyhow::Error, features: &Features) -> pb::Error {
    error::to_message(error, features)
}

/// What an error is, besides its texts.
fn what(error: &anyhow::Error) -> (bool, Option<Absent>, Option<&Failed>) {
    let cancelled = error.downcast_ref::<Cancelled>().is_some();
    (
        cancelled,
        error.downcast_ref().copied(),
        error.downcast_ref(),
    )
}

/// Both sides use the two functions as these pointers.
#[test]
fn errors_cross_through_plain_functions() {
    let write: fn(&anyhow::Error, &Features) -> Vec<u8> = error::write::<pb::Error>;
    let read: fn(&[u8], &Features) -> anyhow::Error = error::read::<pb::Error>;
    let all = without(&[]);
    assert_eq!(read(&write(&anyhow!("x"), &all), &all).to_string(), "x");
}

#[test]
fn an_error_comes_back_as_it_was() {
    let predates = |feature| absent(feature, Why::Predates);
    let on_error = Err::<(), _>(failed()).context("a").context("b");
    let chains = [
        anyhow!("alone"),
        anyhow!("").context("").context("above empty ones"),
        anyhow!("a\nb").context("c: d").context("é🦀"),
        anyhow!(std::io::Error::other(failed())).context("a source"),
        anyhow!(Cancelled),
        anyhow!(Cancelled).context("above").context("more above"),
        anyhow!("below").context("more").context(Cancelled),
        anyhow!("below").context(Cancelled).context("above"),
        on_error.expect_err("fails"),
        anyhow!("below").context(failed()).context("above"),
        anyhow::Error::msg(predates(&features::TARGET_TIMEOUT)).context("cannot be sent"),
        anyhow!("below").context(predates(&features::DRIVER)),
        anyhow::Error::msg(absent(&features::PLUGIN_ASSETS, Why::HostCannotCarry)),
    ];
    let all = without(&[]);
    for error in chains {
        let bytes = write(&error, &all);
        let back = read(&bytes);
        assert_eq!(texts(&back), texts(&error));
        assert_eq!(what(&back), what(&error), "{error:#}");
        // So another trip, through the plugin and out again, changes nothing.
        assert_eq!(write(&back, &all), bytes, "{error:#}");
    }
}

#[test]
fn texts_stay_above_and_below_the_typed_error() {
    let error = anyhow!("d").context("c").context(Cancelled);
    let error = error.context("b").context("a");
    let sent = message(&error, &without(&[]));
    assert_eq!(sent.frames, ["a", "b"]);
    assert_eq!(sent.causes, ["c", "d"]);
    assert!(matches!(sent.typed, Some(Typed::Cancelled(_))));
}

/// What a sender refused to send answers the call it failed.
#[test]
fn a_refused_message_crosses_as_absent() {
    let off = without(&[&features::TARGET_TIMEOUT]);
    let mut def = pb::Def {
        timeout_ms: Some(1),
        ..Default::default()
    };
    let refused = def.outgoing(&off).expect_err("the feature is off");
    let back = read(&write(&refused.into(), &off));
    let absent: &Absent = back.downcast_ref().expect("the absence");
    assert_eq!(absent.feature, &features::TARGET_TIMEOUT);
    assert_eq!(back.to_string(), "Def.timeout_ms cannot be sent");
}

#[test]
fn an_arm_that_is_off_is_text() {
    let off = without(&[&features::LOG_TARGET]);
    let error = anyhow!("c").context(failed()).context("a");
    let sent = message(&error, &off);
    assert_eq!(sent.frames, ["a", "//go/x:lib failed", "c"]);
    assert_eq!((sent.typed, sent.causes.len()), (None, 0));
    assert_eq!(texts(&read(&write(&error, &off))), texts(&error));
}

#[test]
fn what_an_arm_cannot_say_is_text() {
    let absent = absent(&features::RUNNER_ROUTES, Why::NotImplemented);
    let error = anyhow::Error::msg(absent).context("a");
    let sent = message(&error, &without(&[]));
    assert_eq!(sent.frames, texts(&error));
    assert_eq!(sent.typed, None);
}

#[test]
fn the_first_arm_the_other_side_knows_is_sent() {
    let timeout = || absent(&features::TARGET_TIMEOUT, Why::Predates);
    let error = anyhow!(Cancelled).context(timeout()).context(failed());
    let sent = message(&error, &without(&[]));
    assert!(matches!(sent.typed, Some(Typed::Cancelled(_))));
    assert_eq!(sent.frames, texts(&error)[..2]);

    let error = anyhow!(failed()).context(timeout());
    let sent = message(&error, &without(&[]));
    assert!(matches!(sent.typed, Some(Typed::Absent(_))));
    assert_eq!(sent.causes, ["//go/x:lib failed"]);
}

/// Of a chain inside of an error, as the schema's own walk shows it.
#[test]
fn a_nested_chain_is_walked() {
    let inner = anyhow!("d").context(Cancelled).context("b");
    let error = anyhow!(Shared(Arc::new(inner))).context("a");
    let back = read(&write(&error, &without(&[])));
    assert_eq!(texts(&back), ["a", "b", "cancelled", "d"]);
    assert!(what(&back).0);
}

#[test]
fn an_unreadable_error_has_a_text_of_its_own() {
    let not_utf8 = [0x0a, 1, 0xff];
    let not_a_field = [0xff; 12];
    for bytes in [&not_utf8[..], &not_a_field] {
        let error = read(bytes);
        assert_eq!(
            error.to_string(),
            "the call failed, and its error is unreadable"
        );
        assert_eq!(error.chain().count(), 2, "what is wrong with it");
    }
    // Wherever it breaks off, there is an error with a text.
    let whole = write(&anyhow!("c").context(failed()).context("a"), &without(&[]));
    for length in 0..whole.len() {
        let error = read(&whole[..length]);
        assert!(!error.to_string().is_empty(), "{length} bytes");
    }
}

#[test]
fn an_error_that_says_nothing_has_a_text_of_its_own() {
    let nothing = "the call failed, and its error says nothing";
    assert_eq!(texts(&read(&[])), [nothing]);
    // An arm that says nothing, too.
    let empty = pb::Error::from_parts(Parts {
        frames: vec![],
        typed: Some(pb::error::Absent::default().into()),
        causes: vec![],
    });
    assert_eq!(texts(&read(&empty.encode_to_vec())), [nothing]);
}

#[test]
fn a_receiver_ignores_what_it_does_not_know() {
    let all = without(&[]);
    let bytes = write(&anyhow!("c").context(Cancelled).context("a"), &all);
    // Field 99 holds an empty message: an added field.
    let added = [&bytes[..], &[0x9a, 0x06, 0]].concat();
    let back = read(&added);
    assert_eq!(texts(&back), ["a", "cancelled", "c"]);
    assert!(what(&back).0);

    // Without the arm that this side knows it is an added arm.
    let mut arm = message(&anyhow!("c").context("a"), &all).encode_to_vec();
    arm.extend([0x9a, 0x06, 0]);
    assert_eq!(texts(&read(&arm)), ["a", "c"]);

    // A field that an arm of this side gained, and a value.
    let arm = b"\x22\x12\x0a\x0btarget.next\x10\x63\x9a\x06\0";
    assert_eq!(texts(&read(arm)), ["`target.next` is not known here"]);
}

#[test]
fn a_receiver_leaves_out_an_arm_that_is_off() {
    let bytes = write(&anyhow!("c").context(failed()).context("a"), &without(&[]));
    let off = without(&[&features::LOG_TARGET]);
    let back = error::read::<pb::Error>(&bytes, &off);
    assert_eq!(texts(&back), ["a", "c"]);
    assert_eq!(what(&back), (false, None, None));
}

fn numbered(name: &str, count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{name}{n}")).collect()
}

/// The outer and the inner half, and between them how many are gone.
fn assert_halves(texts: &[String], name: &str, count: usize, max: usize) {
    let inner = max - max / 2 - 1;
    let mut expected = numbered(name, max / 2);
    expected.push(format!("… {} more errors …", count - max + 1));
    expected.extend(numbered(name, count).split_off(count - inner));
    assert_eq!(texts.len(), max);
    assert_eq!(texts, expected);
}

#[test]
fn both_sides_cut_a_long_chain() {
    let (above, below) = (ERROR_FRAMES_MAX + 9, ERROR_CAUSES_MAX + 1);
    let whole = Parts {
        frames: numbered("f", above),
        typed: Some(pb::error::Cancelled::default().into()),
        causes: numbered("c", below),
    };
    let stack = |texts: &[String], below| {
        let inner_first = texts.iter().rev().cloned();
        inner_first.fold(below, |below, text| Some(over(below, text)))
    };
    let cancelled = over(stack(&whole.causes, None), Cancelled);
    let error = stack(&whole.frames, Some(cancelled)).expect("an error");

    let sent = message(&error, &without(&[]));
    assert_halves(&sent.frames, "f", above, ERROR_FRAMES_MAX);
    assert_halves(&sent.causes, "c", below, ERROR_CAUSES_MAX);

    // A peer that sends it whole.
    let back = read(&pb::Error::from_parts(whole).encode_to_vec());
    let sent = sent.into_parts();
    let cancelled = vec!["cancelled".to_owned()];
    let expected = [sent.frames, cancelled, sent.causes].concat();
    assert_eq!(texts(&back), expected);
    assert!(what(&back).0);
}

#[test]
fn what_a_terminal_acts_on_is_written_out_by_the_receiver() {
    let error = anyhow!("b\x1b[2J").context(Cancelled).context("a\n\t\r");
    let sent = message(&error, &without(&[]));
    assert_eq!(
        (&*sent.frames, &*sent.causes),
        (&["a\n\t\r".to_owned()][..], &["b\x1b[2J".to_owned()][..])
    );
    let back = read(&sent.encode_to_vec());
    assert_eq!(texts(&back), ["a\n\t\\x0d", "cancelled", "b\\x1b[2J"]);
}

#[test]
fn both_sides_cut_long_texts() {
    let long = format!("start{}end", "é".repeat(ERROR_TEXT_MAX_BYTES));
    let error = anyhow!(long.clone()).context(Cancelled).context("short");
    let whole = pb::Error::from_parts(Parts {
        frames: vec!["short".into()],
        typed: Some(pb::error::Cancelled::default().into()),
        causes: vec![long],
    });
    let sent = message(&error, &without(&[]));
    let back = read(&whole.encode_to_vec());
    assert_eq!(texts(&back), ["short", "cancelled", &sent.causes[0]]);

    let cut = &sent.causes[0];
    assert!(cut.starts_with("starté") && cut.ends_with("éend"));
    assert!(cut.contains("é…é"));
    let total = cut.len() + "short".len();
    assert!((ERROR_TEXT_MAX_BYTES - 4..=ERROR_TEXT_MAX_BYTES).contains(&total));
}

#[test]
fn a_panic_is_only_text() {
    let all = without(&[]);
    let sent = error::write_text::<pb::Error>("boom");
    assert_eq!(sent, write(&anyhow!("boom"), &all));
    let back = read(&sent);
    assert_eq!(texts(&back), ["boom"]);
    assert_eq!(what(&back), (false, None, None));

    let long = "x".repeat(2 * ERROR_TEXT_MAX_BYTES);
    let back = read(&error::write_text::<pb::Error>(&long));
    assert!(back.to_string().len() <= ERROR_TEXT_MAX_BYTES);
}
