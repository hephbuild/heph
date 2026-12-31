//! Typed diagnostics: the user-facing [`Diagnostic`] (defined in `hcore`, so
//! the event wire can carry it) and the engine's typed boundary frames
//! ([`StageFrame`]).
//!
//! A `StageFrame` has a text, such as `get_def: //p:t`, for `{:#}` logs and
//! `RUST_LOG`. A renderer recognises the frame by type instead. It takes the
//! stage and the target from the innermost one ([`innermost_stage_frame`]) and
//! leaves the frames themselves out of the cause it prints ([`cause_frames`]).
//!
//! **Never hashed.** None of these types implements `Hash`, so nothing
//! about a diagnostic or a stage frame can reach a def hash, `hashin` or a
//! cache key. Each refusal below follows a twin that compiles and differs only
//! in the derive: the twin proves every path resolves, so the derive is the
//! only thing left to fail. The `E0277` (the missing `Hash`) each refusal names
//! documents the expected error; stable rustdoc does not check it.
//!
//! ```
//! #[derive(Clone)]
//! struct Keyed(plugin::diagnostic::Diagnostic, plugin::diagnostic::SourceLoc);
//! #[derive(Clone)]
//! struct Framed(plugin::diagnostic::StageFrame);
//! #[derive(Clone)]
//! struct Recorded(plugin::error::FailureRecord);
//! #[derive(Clone)]
//! struct Located(plugin::provider::SpecSource, plugin::diagnostic::Span);
//! # fn main() {}
//! ```
//!
//! `no_hash_on_spec_source` (where a provider declared a target,
//! [`TargetSpec::source`](crate::provider::TargetSpec::source)):
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Located(plugin::provider::SpecSource);
//! # fn main() {}
//! ```
//!
//! `no_hash_on_span`:
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Located(plugin::diagnostic::Span);
//! # fn main() {}
//! ```
//!
//! `failure_record_has_no_hash` (the compacted failure, `hcore::failure`):
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Recorded(plugin::error::FailureRecord);
//! # fn main() {}
//! ```
//!
//! `no_hash_on_diagnostic`:
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Keyed(plugin::diagnostic::Diagnostic);
//! # fn main() {}
//! ```
//!
//! `no_hash_on_source_loc`:
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Keyed(plugin::diagnostic::SourceLoc);
//! # fn main() {}
//! ```
//!
//! `no_hash_on_stage_frame`:
//! ```compile_fail,E0277
//! #[derive(Hash)]
//! struct Framed(plugin::diagnostic::StageFrame);
//! # fn main() {}
//! ```

use crate::error::MultiError;
use hcore::failure::CAUSES_CAP;
use hmodel::htaddr::Addr;
use std::fmt;

pub use hcore::diagnostic::{
    Diagnostic, Hint, HintKind, LineCol, SourceLoc, Span, Stage, escape_control,
};

/// The engine boundary a [`StageFrame`] was added at. Each variant's doc starts
/// with the frame's text. [`Run`](Self::Run) names its target because, under a
/// credential's acquisition, no other frame says which run failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// `get spec: //p:t`: looking up a runtime input's spec while collecting
    /// its consumer's transitive deps. The error is the input's own.
    GetSpec,
    /// `get_def: //p:t`: resolving a target's def (its spec, then the driver's
    /// parse).
    GetDef,
    /// `link`: resolving a def's inputs and outputs.
    Link,
    /// `meta`: hashing a def's inputs.
    Meta,
    /// `execute //p:t`: running a target, or reading its cached result.
    Execute,
    /// `run //p:t`: the driver's run of a target.
    Run,
    /// `resolve scratch for //p:t`: resolving the scratch slots a run names.
    ResolveScratch,
    /// `acquire scratch for //p:t`: taking those slots.
    AcquireScratch,
    /// `resolve deferred values for //p:t`: reading and substituting a def's
    /// `${read://…}` values.
    ResolveDeferred,
    /// `resolve credentials for //p:t`: resolving the credentials a run names.
    ResolveCredentials,
    /// `credentials for //p:t`: acquiring or presenting them.
    Credentials,
    /// `admitting //p:t`: waiting for the run's resources.
    Admit,
}

impl Boundary {
    /// Its name, as a [`FailureRecord::boundary`](hcore::failure::FailureRecord::boundary)
    /// holds it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GetSpec => "get_spec",
            Self::GetDef => "get_def",
            Self::Link => "link",
            Self::Meta => "meta",
            Self::Execute => "execute",
            Self::Run => "run",
            Self::ResolveScratch => "resolve_scratch",
            Self::AcquireScratch => "acquire_scratch",
            Self::ResolveDeferred => "resolve_deferred",
            Self::ResolveCredentials => "resolve_credentials",
            Self::Credentials => "credentials",
            Self::Admit => "admit",
        }
    }

    /// The stage a failure under this boundary belongs to.
    pub fn stage(self) -> Stage {
        match self {
            Self::GetSpec => Stage::Spec,
            Self::GetDef => Stage::Parse,
            Self::Link | Self::Meta => Stage::Link,
            Self::Execute
            | Self::Run
            | Self::ResolveScratch
            | Self::AcquireScratch
            | Self::ResolveDeferred
            | Self::ResolveCredentials
            | Self::Credentials
            | Self::Admit => Stage::Run,
        }
    }
}

/// A typed engine-boundary context: which stage, which target. Add it with
/// [`StageContext::stage`], never with a bare `.context(..)`. Then each frame is
/// the only one of its type on its anyhow level (see `hcore::hmemoizer::nest`),
/// and the walker can tell two of them apart.
#[derive(Debug, Clone)]
pub struct StageFrame {
    pub boundary: Boundary,
    pub addr: Addr,
}

impl StageFrame {
    pub fn stage(&self) -> Stage {
        self.boundary.stage()
    }
}

impl fmt::Display for StageFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.boundary {
            Boundary::GetSpec => write!(f, "get spec: {}", self.addr.format()),
            Boundary::GetDef => write!(f, "get_def: {}", self.addr.format()),
            Boundary::Link => f.write_str("link"),
            Boundary::Meta => f.write_str("meta"),
            Boundary::Execute => write!(f, "execute {}", self.addr.format()),
            Boundary::Run => write!(f, "run {}", self.addr.format()),
            Boundary::ResolveScratch => write!(f, "resolve scratch for {}", self.addr.format()),
            Boundary::AcquireScratch => write!(f, "acquire scratch for {}", self.addr.format()),
            Boundary::ResolveDeferred => {
                write!(f, "resolve deferred values for {}", self.addr.format())
            }
            Boundary::ResolveCredentials => {
                write!(f, "resolve credentials for {}", self.addr.format())
            }
            Boundary::Credentials => write!(f, "credentials for {}", self.addr.format()),
            Boundary::Admit => write!(f, "admitting {}", self.addr.format()),
        }
    }
}

impl std::error::Error for StageFrame {}

/// The frame a managed driver's call adds over its error (`driver run`,
/// `driver run_shell`, `shell fallback`). It says where the error came back
/// from, never what went wrong. A `{:#}` log line keeps it and a rendered
/// message leaves it out, so it is typed, not matched as text.
#[derive(Debug, Clone, Copy)]
pub struct DriverCall(pub &'static str);

impl fmt::Display for DriverCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for DriverCall {}

/// Hints the engine adds to a run's failure about what happened beside it,
/// such as a credential whose refresh ahead of expiry failed. The failure's
/// record appends them, and a rendered message leaves the frame out, so the
/// hints do not change the failure's own words.
#[derive(Debug, Clone)]
pub struct HintFrame(pub Vec<hcore::diagnostic::Hint>);

impl fmt::Display for HintFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for h in &self.0 {
            if !first {
                f.write_str("; ")?;
            }
            first = false;
            f.write_str(&h.text)?;
        }
        Ok(())
    }
}

impl std::error::Error for HintFrame {}

/// The `credential_refresh` events of a run that failed. The failure's
/// record keeps them, and a rendered message leaves the frame out. They
/// carry no material.
#[derive(Debug, Clone)]
pub struct RefreshEventsFrame(pub Vec<hcore::events::CredentialRefreshData>);

impl fmt::Display for RefreshEventsFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} credential refresh event(s)", self.0.len())
    }
}

impl std::error::Error for RefreshEventsFrame {}

/// The hint that the exec runner of a failed command supplies, as the runner
/// wrote it. The failure's record appends it to the other hints, and a rendered
/// message leaves the frame out.
///
/// It is not a [`HintFrame`], because a chain can have both, and a reader takes
/// only the first of one type.
#[derive(Debug, Clone)]
pub struct RunnerHintFrame(pub String);

impl fmt::Display for RunnerHintFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunnerHintFrame {}

/// Whether `f` is an engine frame a rendered message leaves out: a
/// [`StageFrame`], a [`DriverCall`], a [`HintFrame`], a
/// [`RefreshEventsFrame`] or a [`RunnerHintFrame`].
pub fn is_internal_frame(f: &hcore::hmemoizer::ErrorFrame<'_>) -> bool {
    f.downcast_ref::<StageFrame>().is_some()
        || f.downcast_ref::<DriverCall>().is_some()
        || f.downcast_ref::<HintFrame>().is_some()
        || f.downcast_ref::<RefreshEventsFrame>().is_some()
        || f.downcast_ref::<RunnerHintFrame>().is_some()
}

/// `e` under a [`StageFrame`] for `boundary` and `addr`.
pub fn with_stage(e: anyhow::Error, boundary: Boundary, addr: &Addr) -> anyhow::Error {
    hcore::hmemoizer::nest(e).context(StageFrame {
        boundary,
        addr: addr.clone(),
    })
}

/// Adds a [`StageFrame`] to a failed result; nothing on success.
pub trait StageContext<T> {
    fn stage(self, boundary: Boundary, addr: &Addr) -> anyhow::Result<T>;
}

impl<T> StageContext<T> for anyhow::Result<T> {
    fn stage(self, boundary: Boundary, addr: &Addr) -> anyhow::Result<T> {
        self.map_err(|e| with_stage(e, boundary, addr))
    }
}

/// The innermost [`StageFrame`] in `e`: the boundary closest to the cause,
/// whose stage and target a renderer reports.
pub fn innermost_stage_frame(e: &anyhow::Error) -> Option<&StageFrame> {
    hcore::hmemoizer::innermost::<StageFrame>(e)
}

/// `e`'s own [`Diagnostic`]: the first on its chain, through shared errors
/// ([`hcore::hmemoizer::frames`]). A diagnostic inside a [`MultiError`]'s member
/// belongs to that member, not to `e`. Taking it would print one member as the
/// whole error and drop the rest.
pub fn find_diagnostic(e: &anyhow::Error) -> Option<&Diagnostic> {
    hcore::hmemoizer::frames(e)
        .into_iter()
        .find_map(|f| f.downcast_ref::<Diagnostic>())
}

/// `e`'s cause as text frames, outermost first. The internal frames
/// ([`is_internal_frame`]) and the empty ones (which only carry data) are left
/// out. Each other frame is whole, as `hcore::hmemoizer::chain_frames` writes
/// it, so a frame that embeds its source's text repeats it.
///
/// `e`'s own [`Diagnostic`] ([`find_diagnostic`]) is printed alone: when there
/// is one, it is the only frame. A [`MultiError`] is one frame listing each
/// member's cause, so every member is shown, each as this function shows it. A
/// surfaced [`TargetFailure`](crate::error::TargetFailure) is its record's
/// diagnostic.
///
/// A not-found a [`MissingDep`](crate::error::MissingDep) on `e` already
/// says ([`MissingDep::says`](crate::error::MissingDep::says)) is left out.
pub fn cause_frames(e: &anyhow::Error) -> Vec<String> {
    if let Some(d) = find_diagnostic(e) {
        return vec![d.to_string()];
    }
    hcore::hmemoizer::frames(e)
        .into_iter()
        .filter(|f| !is_internal_frame(f) && !crate::error::MissingDep::says(e, f))
        .map(|f| frame_text(&f))
        .filter(|s| !s.is_empty())
        .collect()
}

/// The frames under `e`'s own [`Diagnostic`] ([`find_diagnostic`]),
/// outermost first: the diagnostic's own causes, which [`cause_frames`] leaves
/// out. Each is that frame's own text, as [`cause_frames`] reads a frame. An
/// internal or empty frame is dropped, and nothing is joined or cut. The list
/// is empty when `e` has no diagnostic, or nothing under it.
///
/// A plugin's host-callback failure is the plugin's diagnostic over the
/// host's chain (`plugin \`p\`: host callback \`c\` failed`, then what the
/// host said): these frames are the host's words.
///
/// A diagnostic whose own text already says the frames under it
/// ([`Diagnostic::restates_source`]) has none: they are not causes. What
/// failed after the exit
/// ([`is_after_exit_frame`](crate::error::is_after_exit_frame)) is not a cause
/// either, wherever it sits: the record tells it in a line of its own.
///
/// At most [`CAUSES_CAP`] are formatted; [`diagnostic_causes_bounded`] also
/// counts the rest.
pub fn diagnostic_causes(e: &anyhow::Error) -> Vec<String> {
    diagnostic_causes_bounded(e, CAUSES_CAP).0
}

/// [`diagnostic_causes`], formatting at most `cap` of them: the causes kept,
/// and how many more there are, counted without formatting an aggregate.
///
/// Each frame is shown whole on purpose. A cause may repeat words its
/// diagnostic or the frame above it already says, and nothing cuts them.
pub fn diagnostic_causes_bounded(e: &anyhow::Error, cap: usize) -> (Vec<String>, usize) {
    let mut frames = hcore::hmemoizer::frames(e)
        .into_iter()
        .skip_while(|f| f.downcast_ref::<Diagnostic>().is_none());
    let mut kept = Vec::new();
    let mut more = 0;
    match frames.next().and_then(|f| f.downcast_ref::<Diagnostic>()) {
        Some(d) if !d.restates_source => {
            for f in frames.filter(|f| {
                !is_internal_frame(f)
                    && !crate::error::is_after_exit_frame(f)
                    && !crate::error::MissingDep::says(e, f)
            }) {
                if kept.len() < cap {
                    let text = frame_text(&f);
                    if !text.is_empty() {
                        kept.push(text);
                    }
                } else if f.downcast_ref::<MultiError>().is_some()
                    || !f.error().to_string().is_empty()
                {
                    more += 1;
                }
            }
        }
        _ => {}
    }
    (kept, more)
}

/// One aggregate member's cause, on one line as its `[i]` shows it: its
/// [`cause_frames`], then the causes of its own diagnostic
/// ([`diagnostic_causes`]: none when it restates them), joined with `: `.
pub fn member_cause(member: &anyhow::Error) -> String {
    let mut parts = cause_frames(member);
    parts.extend(diagnostic_causes(member));
    parts.join(": ")
}

/// One frame's text: a [`MultiError`] as each member's cause, a surfaced
/// [`TargetFailure`](crate::error::TargetFailure) as its record's diagnostic,
/// any other frame as its own `Display`.
fn frame_text(f: &hcore::hmemoizer::ErrorFrame<'_>) -> String {
    if let Some(multi) = f.downcast_ref::<MultiError>() {
        members_cause(multi)
    } else if let Some(t) = f.downcast_ref::<crate::error::TargetFailure>() {
        // A surfaced failure holds no chain: its cause is its record's
        // diagnostic.
        t.record.diagnostic.to_string()
    } else {
        f.error().to_string()
    }
}

/// A [`MultiError`]'s text with each member's [`member_cause`] in place of
/// its `{:#}`, in the layout its `Display` has. Only the first
/// [`CAUSES_CAP`] members are formatted; the rest are counted, `+N more`.
fn members_cause(multi: &MultiError) -> String {
    use std::fmt::Write as _;
    let n = multi.0.len();
    let mut out = format!("{n} errors:");
    for (i, member) in multi.0.iter().take(CAUSES_CAP).enumerate() {
        write!(out, "\n  [{i}] {}", member_cause(member)).unwrap_or_default();
    }
    if n > CAUSES_CAP {
        write!(out, "\n  +{} more", n - CAUSES_CAP).unwrap_or_default();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CancelledError, is_cancelled};
    use std::sync::Arc;

    fn addr(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    /// `e` as a memoizer hands it to a second waiter.
    fn shared(e: anyhow::Error) -> anyhow::Error {
        let arc = Arc::new(e);
        let keep = Arc::clone(&arc);
        let out = hcore::hmemoizer::unwrap_arc_err(arc);
        drop(keep);
        out
    }

    #[test]
    fn walker_finds_cancel_through_shared_anyhow() {
        let e = shared(with_stage(
            shared(anyhow::Error::new(CancelledError).context("waiting")),
            Boundary::Execute,
            &addr("//a:x"),
        ))
        .context("outer");
        assert!(e.downcast_ref::<CancelledError>().is_none());
        assert!(hcore::hmemoizer::find::<CancelledError>(&e).is_some());
        assert!(is_cancelled(&e));
    }

    #[test]
    fn walker_innermost_stage_frame_wins() {
        let leaf = anyhow::anyhow!("boom");
        let c = with_stage(leaf, Boundary::GetDef, &addr("//c:t"));
        let b = with_stage(
            shared(c).context("collecting"),
            Boundary::GetDef,
            &addr("//b:t"),
        );
        let a = with_stage(
            with_stage(b, Boundary::Link, &addr("//a:t")),
            Boundary::Execute,
            &addr("//a:t"),
        );
        let frame = innermost_stage_frame(&a).expect("a stage frame");
        assert_eq!(frame.addr, addr("//c:t"));
        assert_eq!(frame.stage(), Stage::Parse);
        // The outermost is still reachable, and every frame keeps its text.
        assert_eq!(
            hcore::hmemoizer::find::<StageFrame>(&a).map(|f| f.boundary),
            Some(Boundary::Execute)
        );
        assert_eq!(
            format!("{a:#}"),
            "execute //a:t: link: get_def: //b:t: collecting: get_def: //c:t: boom"
        );
    }

    /// A transitive dep's spec lookup keeps its `get spec:` text and is a
    /// spec-stage failure of the dep, not of its consumer.
    #[test]
    fn get_spec_frame_is_the_deps_spec_stage() {
        let e = with_stage(
            with_stage(anyhow::anyhow!("boom"), Boundary::GetSpec, &addr("//d:t")),
            Boundary::Link,
            &addr("//a:t"),
        );
        let frame = innermost_stage_frame(&e).expect("a stage frame");
        assert_eq!(
            (frame.boundary, frame.addr.clone(), frame.stage()),
            (Boundary::GetSpec, addr("//d:t"), Stage::Spec)
        );
        assert_eq!(format!("{e:#}"), "link: get spec: //d:t: boom");
        assert_eq!(cause_frames(&e), ["boom"]);
    }

    /// A missing dep reached through two dependents, built as the engine
    /// builds it: the cause is the `MissingDep`'s words alone. No
    /// dependent's `InputDefFailed` says its `origin_id` (`dep|lib`) or the
    /// address again. The not-found under the `MissingDep` is not repeated,
    /// because the `MissingDep` says it, but it stays downcastable.
    #[test]
    fn a_missing_dep_is_said_once_without_option_ids() {
        use crate::error::{InputDefFailed, MissingDep, TargetNotFoundError};
        let missing = MissingDep {
            dep: addr("//d:missing"),
            declarer: addr("//c:y"),
            option: Some("deps"),
            at: None,
        };
        let said = missing.to_string();
        let input = |e: anyhow::Error, input: &str, declarer: &str| {
            with_stage(
                shared(e).context(InputDefFailed {
                    input: addr(input),
                    declarer: addr(declarer),
                    origin_id: "dep|lib".to_owned(),
                }),
                Boundary::GetDef,
                &addr(declarer),
            )
        };
        let e = with_stage(
            anyhow::Error::new(TargetNotFoundError {
                addr: addr("//d:missing"),
            }),
            Boundary::GetDef,
            &addr("//d:missing"),
        )
        .context(missing.clone());
        let e = with_stage(e, Boundary::GetDef, &addr("//c:y"));
        let e = input(input(e, "//c:y", "//b:x"), "//b:x", "//a:root");
        assert_eq!(cause_frames(&e), std::slice::from_ref(&said));
        assert!(hcore::hmemoizer::downcast_chain_ref::<TargetNotFoundError>(&e).is_some());

        // A not-found of an address other than the missing dep's is its own.
        let other = anyhow::Error::new(TargetNotFoundError {
            addr: addr("//d:other"),
        })
        .context(missing);
        assert_eq!(
            cause_frames(&other),
            [said, "target not found: //d:other".to_owned()]
        );
    }

    /// A renderer prints no engine frame as part of the cause.
    #[test]
    fn rendered_messages_have_no_internal_frames() {
        let a = addr("//a:x");
        let e = anyhow::anyhow!("process exited with status 5").context(DriverCall("driver run"));
        let e = with_stage(e, Boundary::Run, &a);
        let e = with_stage(shared(e), Boundary::Execute, &a);
        let e = with_stage(with_stage(e, Boundary::Meta, &a), Boundary::Link, &a);
        let e = with_stage(e, Boundary::GetDef, &a);
        let frames = cause_frames(&e);
        assert_eq!(frames, ["process exited with status 5"]);
        for f in &frames {
            for internal in ["get_def:", "link", "meta", "execute "] {
                assert!(!f.starts_with(internal), "{f}");
            }
        }
    }

    /// The run's own boundaries (scratch, deferred values, credentials,
    /// admission) keep their text in `{:#}` but are not cause lines, so a
    /// credential's failure prints as the credential's own error.
    #[test]
    fn run_preparation_boundaries_are_not_cause_lines() {
        let a = addr("//a:x");
        for (boundary, text) in [
            (Boundary::ResolveScratch, "resolve scratch for //a:x"),
            (Boundary::AcquireScratch, "acquire scratch for //a:x"),
            (
                Boundary::ResolveDeferred,
                "resolve deferred values for //a:x",
            ),
            (
                Boundary::ResolveCredentials,
                "resolve credentials for //a:x",
            ),
            (Boundary::Credentials, "credentials for //a:x"),
            (Boundary::Admit, "admitting //a:x"),
        ] {
            assert_eq!(boundary.stage(), Stage::Run, "{boundary:?}");
            let e = with_stage(anyhow::anyhow!("credential `ci` failed"), boundary, &a);
            let e = with_stage(shared(e), Boundary::Execute, &a);
            assert_eq!(
                format!("{e:#}"),
                format!("execute //a:x: {text}: credential `ci` failed")
            );
            assert_eq!(cause_frames(&e), ["credential `ci` failed"], "{boundary:?}");
            let frame = innermost_stage_frame(&e).expect("frame");
            assert_eq!((frame.boundary, frame.stage()), (boundary, Stage::Run));
        }
    }

    #[test]
    fn a_diagnostic_is_printed_alone() {
        let d = Diagnostic::new(Stage::Eval, "name `x` is not defined")
            .with_location(SourceLoc::checked("p/BUILD".into(), 3, 1).expect("loc"));
        let e = anyhow::Error::new(d)
            .context("pkg: `p`")
            .context("probing package `//p`");
        let e = with_stage(e, Boundary::GetDef, &addr("//p:t"));
        assert_eq!(cause_frames(&e), ["p/BUILD:3:1: name `x` is not defined"]);
    }

    /// A keep-going link records every broken input as one `MultiError`. One
    /// member's diagnostic is that member's, so it does not stand for the
    /// whole error, and no member's stage frames are printed.
    #[test]
    fn multierror_members_each_keep_their_cause() {
        let d = Diagnostic::new(Stage::Eval, "name `x` is not defined")
            .with_location(SourceLoc::checked("a/BUILD".into(), 3, 1).expect("loc"));
        let with_d = with_stage(anyhow::Error::new(d), Boundary::GetDef, &addr("//a:x"));
        let plain = with_stage(
            anyhow::anyhow!("target //b:y not found"),
            Boundary::GetDef,
            &addr("//b:y"),
        );
        let e = with_stage(
            anyhow::Error::new(MultiError(vec![with_d, plain])),
            Boundary::Link,
            &addr("//app:bin"),
        );
        assert!(
            find_diagnostic(&e).is_none(),
            "a member's is not the error's"
        );
        assert_eq!(
            cause_frames(&e),
            ["2 errors:\n  [0] a/BUILD:3:1: name `x` is not defined\n  [1] target //b:y not found"]
        );

        // Two members with stage frames and no diagnostic.
        let staged = |s: &str, a: &str| {
            with_stage(
                with_stage(anyhow::anyhow!("{s}"), Boundary::Run, &addr(a)),
                Boundary::Execute,
                &addr(a),
            )
        };
        let e = anyhow::Error::new(MultiError(vec![
            staged("exit 1", "//a:x"),
            staged("exit 2", "//b:y"),
        ]));
        let frames = cause_frames(&e);
        assert_eq!(frames, ["2 errors:\n  [0] exit 1\n  [1] exit 2"]);
        assert!(!frames[0].contains("execute "), "{frames:?}");
    }

    /// An aggregate's text lists its first [`CAUSES_CAP`] members and counts
    /// the rest. A member with its own diagnostic says that diagnostic's
    /// causes after it, unless the diagnostic restates them.
    #[test]
    fn an_aggregates_text_is_bounded_and_keeps_member_causes() {
        let e = anyhow::Error::new(MultiError(
            (0..CAUSES_CAP + 4)
                .map(|i| anyhow::anyhow!("m{i}"))
                .collect(),
        ));
        let text = cause_frames(&e).join("\n");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.first(), Some(&"20 errors:"));
        assert_eq!(lines.get(CAUSES_CAP), Some(&"  [15] m15"));
        assert_eq!(lines.last(), Some(&"  +4 more"));
        assert_eq!(lines.len(), CAUSES_CAP + 2);

        let member = anyhow::anyhow!("io: refused")
            .context("reading cfg.json")
            .context(Diagnostic::new(Stage::Run, "host callback failed"));
        let restating = anyhow::anyhow!("unknown option `x`").context(Diagnostic {
            restates_source: true,
            ..Diagnostic::new(Stage::Parse, "unknown option `x` for `bash`")
        });
        let e = anyhow::Error::new(MultiError(vec![member, restating]))
            .context(Diagnostic::new(Stage::Link, "inputs broken"));
        assert_eq!(
            diagnostic_causes(&e),
            [
                "2 errors:\n  [0] host callback failed: reading cfg.json: io: refused\n  [1] unknown option `x` for `bash`"
            ]
        );
    }
}
