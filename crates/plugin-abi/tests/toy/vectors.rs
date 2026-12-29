//! Converters are held to what is recorded of them: number 5 changed a message, and number 14 put ops
//! in the place of others and took one away.

use super::reshapes::{Reshape0012 as _, Reshape0014 as _};
use super::revs::{R0012, R0014};
use super::{features, wire};
use plugin_abi::vectors::record::{Converter, Recording, UPDATE, hold};
use std::path::{Path, PathBuf};

const CONVERTERS: &[Converter] = &[(5, number_5), (14, number_14)];

fn number_5(to: &mut Recording) {
    let hash = Some("h".to_owned());
    let old = |pty| wire::Def {
        hash: hash.clone(),
        pty,
        ..Default::default()
    };
    let new = |kind| wire::Def {
        hash: hash.clone(),
        terminal: wire::Terminal {
            kind,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let kinds = [
        wire::TERMINAL_KIND_NONE,
        wire::TERMINAL_KIND_PTY,
        wire::TERMINAL_KIND_UNSPECIFIED,
    ];
    let mut newer = vec![wire::Def::default(), new(None)];
    newer.extend(kinds.map(|kind| new(Some(kind))));
    to.message([None, Some(false), Some(true)].map(old).into(), newer);
}

fn number_14(to: &mut Recording) {
    let names = |count| ["a", "b"].map(str::to_owned).into_iter().take(count);
    let hint = |target: &str, taken| {
        let request = wire::HintRequest {
            target: Some(target.to_owned()),
            ..Default::default()
        };
        (
            request,
            wire::HintReply {
                taken,
                ..Default::default()
            },
        )
    };
    let advise = |count, taken| {
        let request = wire::AdviseRequest {
            targets: names(count).collect(),
            ..Default::default()
        };
        (
            request,
            wire::AdviseReply {
                taken,
                ..Default::default()
            },
        )
    };
    let reply = |count| advise(0, count).1;
    to.inbound(
        (21, 22),
        [Some(0), Some(1), Some(2)]
            .map(|taken| (hint("a", None).0, reply(taken)))
            .into(),
        |m, hop| R0014.inbound_executor_hint(m, hop),
        |m, hop| R0014.inbound_executor_hint_reply(m, hop),
    );
    to.outbound(
        (22, 21),
        [0, 1, 2]
            .map(|count| (advise(count, None).0, hint("", Some(true)).1))
            .into(),
        |m, hop| R0014.outbound_executor_advise(m, hop),
        |m, hop| R0014.outbound_executor_advise_reply(m, hop),
    );
    let ended = wire::EndedRequest {
        target: Some("a".to_owned()),
        error: Some("why".to_owned()),
        ..Default::default()
    };
    let settled = |count| wire::SettledRequest {
        targets: names(count).collect(),
        ..Default::default()
    };
    let notes = |count| wire::SettledReply {
        notes: names(count).collect(),
        ..Default::default()
    };
    to.inbound(
        (17, 23),
        vec![(ended.clone(), notes(1)), (ended, notes(2))],
        |m, hop| R0014.inbound_hook_ended(m, hop),
        |m, hop| R0014.inbound_hook_ended_reply(m, hop),
    );
    to.outbound(
        (23, 17),
        [1, 2]
            .map(|count| (settled(count), wire::EndedReply::default()))
            .into(),
        |m, hop| R0014.outbound_hook_settled(m, hop),
        |m, hop| R0014.outbound_hook_settled_reply(m, hop),
    );
    let resize = wire::ResizeRequest {
        rows: Some(7),
        ..Default::default()
    };
    to.removed(28, vec![resize], |m, hop| {
        R0014.inbound_runner_resize(m, hop)
    });
}

fn revs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/toy/revs")
}

/// Writes the files with `HEPH_VECTORS_UPDATE=1`.
#[test]
fn each_does_what_is_recorded() {
    let update = std::env::var_os(UPDATE).is_some();
    hold(&revs(), features::ALL, CONVERTERS, update).unwrap_or_else(|wrong| panic!("{wrong}"));
}

fn banner(to: &mut Recording, text: &str) {
    to.removed(19, vec![wire::BeepRequest::default()], |m, hop| {
        R0012.inbound_heph_beep(m, hop)
    });
    to.removed(20, vec![wire::BannerRequest::default()], |_, _| {
        Ok(wire::BannerReply {
            text: Some(text.to_owned()),
            ..Default::default()
        })
    });
}

/// A converter that gives something else than it did, one that nothing is recorded of, a file that
/// no converter is held to, and examples that no peer sends.
#[test]
fn what_differs_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let held = |converters: &[Converter], update| {
        hold(dir.path(), features::ALL, converters, update).map_err(|err| err.to_string())
    };
    let refused = |converters: &[Converter]| held(converters, false).expect_err("refused");
    let merged: &[Converter] = &[(13, |to| banner(to, "a"))];
    let missing = refused(merged);
    assert!(
        missing.starts_with("r0013.vectors: ")
            && missing.ends_with("HEPH_VECTORS_UPDATE=1 writes what a new converter gives"),
        "{missing}"
    );
    held(merged, true).expect("written");
    let file = std::fs::read_to_string(dir.path().join("r0013.vectors")).expect("the file");
    assert_eq!(
        file,
        "heph-vectors 1\n\ninbound 19\nin -\nout -\n\ninbound 20\nin -\nout 0a0161\n"
    );
    assert_eq!(held(merged, false), Ok(()));

    assert_eq!(
        refused(&[(13, |to| banner(to, "b"))]),
        "r0013.vectors: line 9, of `inbound 20`: recorded is `out 0a0161`, and the converter gives \
         `out 0a0162`. A merged number's converter never does anything else than it did: undo the \
         change. If the number is not merged yet and this is meant, record it with \
         HEPH_VECTORS_UPDATE=1, then run `cargo run -p protogen -- seal`"
    );
    assert_eq!(
        refused(&[]),
        "r0013.vectors: nothing holds a converter to it: list its number with its examples"
    );
    let retired: &[Converter] = &[(5, |to| {
        let old = wire::Def {
            pty: Some(true),
            ..Default::default()
        };
        to.message(vec![], vec![old]);
    })];
    let wrong = held(retired, true).expect_err("number 5 has no `pty`");
    assert!(
        wrong.starts_with("r0005.vectors: down Def: the example is no message of number 5: "),
        "{wrong}"
    );
}
