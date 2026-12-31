//! Failures (`error.proto`): heph's [`Diagnostic`], and its typed errors in [`errors`].
//!
//! Nothing here can fail, because these messages exist to be shown. A text that is too long is cut
//! at a character boundary. An unknown value is read as the nearest known one. The rest is kept.
//! Both directions apply the limits, so neither side sends more than the other one takes.

pub mod errors;

use super::unless_empty;
use crate::protocol::pb;
use crate::session::error::Words;
use buffa::EnumValue;
use hcore::diagnostic::FILE_CAP;
use hplugin::diagnostic::{Diagnostic, Hint, HintKind, LineCol, SourceLoc, Stage};

/// `d` without its `addr`, for which the schema has no place.
pub fn diagnostic_to_pb(d: &Diagnostic) -> pb::Diagnostic {
    let Diagnostic {
        stage,
        addr: _,
        message,
        location,
        snippet,
        hints,
        plugin,
        truncated,
        restates_source,
    } = d.clone().bounded();
    pb::Diagnostic {
        message: Some(message),
        location: location.and_then(location_to_pb).into(),
        snippet,
        hints: hints.into_iter().map(hint_to_pb).collect(),
        stage: Some(stage_to_pb(stage).into()),
        plugin,
        truncated: truncated.then_some(true),
        restates_source: restates_source.then_some(true),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None` for a diagnostic without a message. Shown alone, it would hide the texts around it.
///
/// Its stage and plugin are what the sender said. heph replaces them with [`errors::failed_call`].
pub(super) fn diagnostic_from_pb(d: pb::Diagnostic) -> Option<Diagnostic> {
    let pb::Diagnostic {
        message,
        location,
        snippet,
        hints,
        stage,
        plugin,
        truncated,
        restates_source,
        __buffa_unknown_fields: _,
    } = d;
    let d = Diagnostic {
        stage: stage_from_pb(stage),
        addr: None,
        message: message.filter(|m| !m.trim().is_empty())?,
        location: location.into_option().and_then(location_from_pb),
        snippet,
        hints: hints.into_iter().filter_map(hint_from_pb).collect(),
        plugin,
        truncated: truncated.unwrap_or_default(),
        restates_source: restates_source.unwrap_or_default(),
    };
    Some(d.bounded())
}

/// The texts of `d` that count toward an error's limits. A diagnostic's own limits are lower, and
/// [`diagnostic_from_pb`] applies them.
fn diagnostic_words(d: &mut pb::Diagnostic) -> Words<'_> {
    let pb::Diagnostic {
        message,
        location,
        snippet,
        hints,
        stage: _,
        plugin,
        truncated: _,
        restates_source: _,
        __buffa_unknown_fields: _,
    } = d;
    // A path is never cut, because a shorter path names another file. One that is too long is
    // dropped, so it takes no room.
    let file = location.as_option().and_then(|l| l.file.as_ref());
    let file = file.map(String::len).filter(|&len| len <= FILE_CAP);
    let hints = hints.iter_mut().filter_map(|hint| hint.text.as_mut());
    let texts = message.iter_mut().chain(snippet).chain(plugin).chain(hints);
    Words {
        whole: file.unwrap_or_default(),
        texts: texts.collect(),
    }
}

/// `stale` is not sent: heph finds it out itself, for its own renderer.
fn location_to_pb(location: SourceLoc) -> Option<pb::SourceLocation> {
    let SourceLoc { file, at, stale: _ } = location;
    if let Err(why) = SourceLoc::check_file(&file) {
        tracing::debug!(%why, "a diagnostic's location is not sent");
        return None;
    }
    Some(pb::SourceLocation {
        file: Some(file),
        line: at.map(|at| at.line),
        col: at.map(|at| at.col),
        __buffa_unknown_fields: Default::default(),
    })
}

fn location_from_pb(location: pb::SourceLocation) -> Option<SourceLoc> {
    let pb::SourceLocation {
        file,
        line,
        col,
        __buffa_unknown_fields: _,
    } = location;
    let file = SourceLoc::file_only(file.unwrap_or_default())
        .inspect_err(|why| tracing::debug!(%why, "a diagnostic's location is dropped"))
        .ok()?;
    let at = match (line, col) {
        (Some(line @ 1..), Some(col @ 1..)) => Some(LineCol { line, col }),
        // A line without a column, or the reverse, is no position. The file is still right.
        _ => None,
    };
    Some(SourceLoc { at, ..file })
}

fn hint_to_pb(hint: Hint) -> pb::Hint {
    let Hint { kind, text } = hint;
    pb::Hint {
        kind: Some(hint_kind_to_pb(kind).into()),
        text: Some(text),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None` for one without a text.
fn hint_from_pb(hint: pb::Hint) -> Option<Hint> {
    let pb::Hint {
        kind,
        text,
        __buffa_unknown_fields: _,
    } = hint;
    let text = unless_empty(&text?)?;
    Some(Hint::new(hint_kind_from_pb(kind), text))
}

fn hint_kind_to_pb(kind: HintKind) -> pb::HintKind {
    match kind {
        HintKind::DidYouMean => pb::HintKind::DidYouMean,
        HintKind::ValidValues => pb::HintKind::ValidValues,
        HintKind::DeclareTool => pb::HintKind::DeclareTool,
        HintKind::SeeLog => pb::HintKind::SeeLog,
        HintKind::CredentialSource => pb::HintKind::CredentialSource,
        HintKind::FreshInvocationId => pb::HintKind::FreshInvocationId,
        HintKind::AddCachePlugin => pb::HintKind::AddCachePlugin,
        HintKind::Other => pb::HintKind::Other,
    }
}

fn hint_kind_from_pb(kind: Option<EnumValue<pb::HintKind>>) -> HintKind {
    let Some(EnumValue::Known(kind)) = kind else {
        return HintKind::Other;
    };
    match kind {
        pb::HintKind::DidYouMean => HintKind::DidYouMean,
        pb::HintKind::ValidValues => HintKind::ValidValues,
        pb::HintKind::DeclareTool => HintKind::DeclareTool,
        pb::HintKind::SeeLog => HintKind::SeeLog,
        pb::HintKind::CredentialSource => HintKind::CredentialSource,
        pb::HintKind::FreshInvocationId => HintKind::FreshInvocationId,
        pb::HintKind::AddCachePlugin => HintKind::AddCachePlugin,
        pb::HintKind::Other | pb::HintKind::HINT_KIND_UNSPECIFIED => HintKind::Other,
    }
}

fn stage_to_pb(stage: Stage) -> pb::Stage {
    match stage {
        Stage::Eval => pb::Stage::Eval,
        Stage::Spec => pb::Stage::Spec,
        Stage::Parse => pb::Stage::Parse,
        Stage::Link => pb::Stage::Link,
        Stage::Run => pb::Stage::Run,
        Stage::Cache => pb::Stage::Cache,
        Stage::Config => pb::Stage::Config,
        Stage::Cli => pb::Stage::Cli,
    }
}

/// heph's type always has a stage. A missing or unknown stage is read as `Run`, which is also how
/// heph reads an unknown stage in a record that a newer heph wrote.
fn stage_from_pb(stage: Option<EnumValue<pb::Stage>>) -> Stage {
    let Some(EnumValue::Known(stage)) = stage else {
        return Stage::Run;
    };
    match stage {
        pb::Stage::Eval => Stage::Eval,
        pb::Stage::Spec => Stage::Spec,
        pb::Stage::Parse => Stage::Parse,
        pb::Stage::Link => Stage::Link,
        pb::Stage::Run | pb::Stage::STAGE_UNSPECIFIED => Stage::Run,
        pb::Stage::Cache => Stage::Cache,
        pb::Stage::Config => Stage::Config,
        pb::Stage::Cli => Stage::Cli,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::sent;
    use super::*;
    use hcore::diagnostic::{HINT_CAP, HINTS_CAP, MESSAGE_CAP, SNIPPET_LINES_CAP};

    /// With every field that the schema has.
    pub(super) fn full() -> Diagnostic {
        Diagnostic {
            stage: Stage::Eval,
            addr: None,
            message: "unknown option `dep`".into(),
            location: Some(SourceLoc::checked("p/BUILD".into(), 4, 5).expect("relative")),
            snippet: Some("4 | target(dep = [])\n  |        ^^^".into()),
            hints: vec![
                Hint::new(HintKind::DidYouMean, "deps"),
                Hint::new(HintKind::ValidValues, "valid options: deps, tools"),
            ],
            plugin: Some("myplugin".into()),
            truncated: true,
            restates_source: true,
        }
    }

    fn cross(d: &Diagnostic) -> Diagnostic {
        diagnostic_from_pb(sent(&diagnostic_to_pb(d))).expect("has a message")
    }

    fn bad(f: impl FnOnce(&mut pb::Diagnostic)) -> Diagnostic {
        let mut d = diagnostic_to_pb(&Diagnostic::new(Stage::Eval, "bad"));
        f(&mut d);
        diagnostic_from_pb(d).expect("has a message")
    }

    #[test]
    fn a_full_diagnostic_comes_back() {
        assert_eq!(cross(&full()), full());
        let least = Diagnostic::new(Stage::Cli, "bad");
        assert_eq!(cross(&least), least);
        let file = SourceLoc::file_only("p/BUILD".into()).expect("relative");
        let whole_file = least.with_location(file);
        assert_eq!(cross(&whole_file), whole_file);
    }

    #[test]
    fn every_stage_and_kind_of_hint_comes_back() {
        for stage in [
            Stage::Eval,
            Stage::Spec,
            Stage::Parse,
            Stage::Link,
            Stage::Run,
            Stage::Cache,
            Stage::Config,
            Stage::Cli,
        ] {
            assert_eq!(cross(&Diagnostic::new(stage, "bad")).stage, stage);
        }
        for kind in [
            HintKind::DidYouMean,
            HintKind::ValidValues,
            HintKind::DeclareTool,
            HintKind::SeeLog,
            HintKind::CredentialSource,
            HintKind::FreshInvocationId,
            HintKind::AddCachePlugin,
            HintKind::Other,
        ] {
            let d = Diagnostic::new(Stage::Run, "bad").with_hint(Hint::new(kind, "do it"));
            assert_eq!(cross(&d), d);
        }
    }

    /// The schema has no field for either of them. If it gets one, change this test.
    #[test]
    fn the_target_and_a_stale_location_stay_behind() {
        let mut d = full().with_addr("//p:t");
        d.location.as_mut().expect("has one").stale = true;
        assert_eq!(cross(&d), full());
    }

    #[test]
    fn what_is_unknown_is_read_as_something_plain() {
        let d = bad(|d| {
            d.stage = Some(EnumValue::Unknown(99));
            d.hints = vec![
                pb::Hint {
                    kind: Some(EnumValue::Unknown(99)),
                    text: Some("a newer one".into()),
                    ..Default::default()
                },
                pb::Hint {
                    text: Some("of no kind".into()),
                    ..Default::default()
                },
                // Without a text, so it is left out.
                pb::Hint::default(),
            ];
        });
        assert_eq!(d.stage, Stage::Run);
        let other = |text| Hint::new(HintKind::Other, text);
        assert_eq!(d.hints, [other("a newer one"), other("of no kind")]);
        assert_eq!(bad(|d| d.stage = None).stage, Stage::Run);
    }

    #[test]
    fn a_diagnostic_without_a_message_is_none() {
        for message in [None, Some(""), Some(" \n\t")] {
            let d = pb::Diagnostic {
                message: message.map(str::to_owned),
                ..diagnostic_to_pb(&full())
            };
            assert_eq!(diagnostic_from_pb(d), None, "{message:?}");
        }
    }

    /// A text of two-byte characters is never cut within one, by the sender or by the receiver.
    #[test]
    fn what_is_too_long_is_cut_on_both_sides() {
        let long = Diagnostic {
            message: format!("\x1b[2J{}", "é".repeat(MESSAGE_CAP)),
            snippet: Some("é\n".repeat(3 * SNIPPET_LINES_CAP)),
            hints: vec![Hint::new(HintKind::Other, "é".repeat(HINT_CAP)); 3 * HINTS_CAP],
            truncated: false,
            ..full()
        };
        let cut = |d: &Diagnostic| {
            assert!(d.truncated);
            assert!(d.message.starts_with("\\x1b[2Jé") && d.message.ends_with('…'));
            assert!(d.message.len() <= MESSAGE_CAP);
            assert_eq!(d.hints.len(), HINTS_CAP);
            assert!(d.hints.iter().all(|h| h.text.len() <= HINT_CAP));
            let lines = d.snippet.as_deref().unwrap_or_default().lines().count();
            assert_eq!(lines, SNIPPET_LINES_CAP + 1);
        };
        let once = cross(&long);
        cut(&once);
        assert_eq!(cross(&once), once, "nothing more is cut");

        // A sender that cuts nothing: the receiver has to.
        let mut raw = diagnostic_to_pb(&full());
        raw.message = Some(long.message);
        raw.snippet = long.snippet;
        raw.hints = long.hints.into_iter().map(hint_to_pb).collect();
        raw.truncated = None;
        cut(&diagnostic_from_pb(raw).expect("has a message"));
    }

    #[test]
    fn a_location_is_kept_as_far_as_it_is_right() {
        let at = |file: &str, line, col| {
            let location = pb::SourceLocation {
                file: Some(file.into()),
                line,
                col,
                ..Default::default()
            };
            bad(|d| d.location = location.into()).location
        };
        let over = "f".repeat(FILE_CAP + 1);
        let files = [
            "",
            "/ws/p/BUILD",
            "\\p",
            "..",
            "p/../../x",
            "p/\x1b[2J",
            &over,
        ];
        for file in files {
            assert_eq!(at(file, Some(1), Some(2)), None, "{file:?}");
            let mut d = full();
            d.location.as_mut().expect("has one").file = file.into();
            assert!(diagnostic_to_pb(&d).location.is_unset(), "{file:?} is sent");
        }
        let whole = SourceLoc::file_only("p/..x/BUILD".into()).ok();
        for (line, col) in [(Some(0), Some(2)), (Some(1), Some(0)), (Some(1), None)] {
            assert_eq!(at("p/..x/BUILD", line, col), whole, "{line:?}:{col:?}");
        }
        let exact = SourceLoc::checked("p/..x/BUILD".into(), 1, 2).ok();
        assert_eq!(at("p/..x/BUILD", Some(1), Some(2)), exact);
    }
}
