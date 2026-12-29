//! An error's chain, taken apart into the texts of its frames around the one
//! typed error in it, and put back together. No message of any interface is
//! named here.

use hcore::hmemoizer::{ErrorFrame, WaitCycle};
use hplugin::diagnostic::Diagnostic;
use hplugin::error::{CancelledError, CycleError, Exit, FramesElided, TargetFailure};

/// Whether `e` is a dependency cycle anywhere in its chain — the one error
/// kind each side of the seam carries as a `Cycle` rather than as text. So is
/// a wait for a memo cell of the plugin's own that was refused for a cycle: it
/// names no target, so it crosses as a cycle with no path.
pub fn is_cycle(e: &anyhow::Error) -> bool {
    use hcore::hmemoizer::downcast_chain_ref;
    downcast_chain_ref::<CycleError>(e).is_some() || downcast_chain_ref::<WaitCycle>(e).is_some()
}

/// The typed error an error crosses the seam with as itself, and which
/// [`chain_frames`] splits a chain around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    /// The [`Diagnostic`] ([`find_diagnostic`](hplugin::diagnostic::find_diagnostic)'s).
    Diagnostic,
    /// The [`CycleError`].
    Cycle,
    /// The [`CancelledError`], or a [`TargetFailure`] recorded as cancelled.
    Cancelled,
}

impl Typed {
    fn is(self, f: &ErrorFrame<'_>) -> bool {
        match self {
            Typed::Diagnostic => f.downcast_ref::<Diagnostic>().is_some(),
            Typed::Cycle => {
                f.downcast_ref::<CycleError>().is_some() || f.downcast_ref::<WaitCycle>().is_some()
            }
            Typed::Cancelled => {
                f.downcast_ref::<CancelledError>().is_some()
                    || f.downcast_ref::<TargetFailure>()
                        .is_some_and(|t| t.record.cancelled)
            }
        }
    }

    /// The typed error `err` crosses as: a dependency cycle or a cancellation
    /// anywhere on its chain (what the error *is*, whatever diagnostic it also
    /// carries), else its [`Diagnostic`]; `None` for none of these.
    pub fn of(err: &anyhow::Error) -> Option<Self> {
        if is_cycle(err) {
            Some(Typed::Cycle)
        } else if hplugin::error::is_cancelled(err) {
            Some(Typed::Cancelled)
        } else {
            Self::diagnostic_of(err)
        }
    }

    /// [`Typed::Diagnostic`] when `err` carries a [`Diagnostic`]: the only
    /// typed error a run failure and a create error send.
    pub fn diagnostic_of(err: &anyhow::Error) -> Option<Self> {
        hplugin::diagnostic::find_diagnostic(err).map(|_| Typed::Diagnostic)
    }
}

/// An error's chain as it crosses the seam: the frames above its typed error
/// and the frames below it, each one frame's own text
/// ([`ErrorFrame::error`]'s `Display`), outermost first. The typed error
/// itself is in neither: it crosses as itself.
///
/// Nothing in it is joined, split, trimmed, compared or dropped, not even an
/// empty frame: the receiver gets exactly the sender's frames, and
/// [`rebuild_chain`] puts them back around the typed error. A frame whose own
/// text embeds its source's therefore says it again, and the host's chain
/// printer, not the seam, decides how to show that.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChainFrames {
    /// The frames above the typed error; the whole chain without one.
    pub frames: Vec<String>,
    /// The frames below the typed error: what it was caused by. Empty
    /// without one.
    pub causes: Vec<String>,
}

impl ChainFrames {
    /// A chain of one frame, `text`: a panic's payload, or a message the
    /// sender wrote itself.
    pub fn one(text: String) -> Self {
        Self::untyped(vec![text])
    }

    /// A chain with no typed error in it: `frames` alone, outermost first.
    pub(crate) fn untyped(frames: Vec<String>) -> Self {
        Self {
            frames,
            causes: Vec::new(),
        }
    }

    /// This chain rebuilt with no typed error, its texts kept as sent
    /// ([`rebuild_chain`] with [`Rebuild::default`]).
    pub fn rebuild(self) -> anyhow::Error {
        rebuild_chain(None, self, Rebuild::default())
    }
}

/// `err`'s chain split around its first frame that is `typed`
/// ([`ChainFrames`]): the frames above it and the frames below it. Without
/// `typed`, or when no frame on the walk is it (an aggregate holding it),
/// `frames` is the whole chain and `causes` is empty.
///
/// Which frame is the typed one is a typed downcast, never a text match.
pub fn chain_frames(err: &anyhow::Error, typed: Option<Typed>) -> ChainFrames {
    chain_frames_with(err, typed, |_| ()).0
}

/// [`chain_frames`], and `payload` of the frame the chain is split at: the
/// typed error's payload (a cycle's path) is read from the very frame the
/// split is around, so the two agree by construction. `None` when the chain
/// is not split.
pub fn chain_frames_with<R>(
    err: &anyhow::Error,
    typed: Option<Typed>,
    payload: impl FnOnce(&ErrorFrame<'_>) -> R,
) -> (ChainFrames, Option<R>) {
    chain_frames_skipping(err, typed, |_| false, payload)
}

/// [`chain_frames_with`] without the frames `skip` holds for, in either
/// list: the ones a carrier sends typed in fields of its own
/// ([`is_after_exit_frame`](hplugin::error::is_after_exit_frame) for a
/// run failure), which its receiver puts back itself, so sent as frames too
/// they would be said twice. `skip` is a typed downcast, never a text match.
pub(crate) fn chain_frames_skipping<R>(
    err: &anyhow::Error,
    typed: Option<Typed>,
    skip: impl Fn(&ErrorFrame<'_>) -> bool,
    payload: impl FnOnce(&ErrorFrame<'_>) -> R,
) -> (ChainFrames, Option<R>) {
    let frames = hcore::hmemoizer::frames(err);
    let at = typed.and_then(|t| frames.iter().position(|f| t.is(f)));
    let typed_payload = at.and_then(|i| frames.get(i)).map(payload);
    let mut chain = ChainFrames::default();
    for (i, f) in frames.iter().enumerate() {
        if Some(i) == at || skip(f) {
            continue;
        }
        let list = match at {
            Some(at) if i > at => &mut chain.causes,
            _ => &mut chain.frames,
        };
        list.push(f.error().to_string());
    }
    (chain, typed_payload)
}

/// A typed error the other side sent, decoded: what [`rebuild_chain`] puts
/// between a chain's causes and its frames.
#[derive(Debug)]
pub enum TypedError {
    Diagnostic(Diagnostic),
    Cycle(CycleError),
    Cancelled,
}

impl TypedError {
    /// The typed error over `causes`, or alone without any.
    fn over(self, causes: Option<anyhow::Error>) -> anyhow::Error {
        match (self, causes) {
            (TypedError::Diagnostic(d), None) => anyhow::Error::new(d),
            (TypedError::Diagnostic(d), Some(c)) => c.context(d),
            (TypedError::Cycle(c), None) => anyhow::Error::new(c),
            (TypedError::Cycle(c), Some(e)) => e.context(c),
            (TypedError::Cancelled, None) => anyhow::Error::new(CancelledError),
            (TypedError::Cancelled, Some(e)) => e.context(CancelledError),
        }
    }
}

/// How [`rebuild_chain`] treats the texts it puts back.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rebuild {
    /// Escape and cap each text ([`bound_text`](hcore::diagnostic::bound_text)
    /// at [`MESSAGE_CAP`](hcore::diagnostic::MESSAGE_CAP)), as any text the
    /// other side puts around a typed error is. An untyped chain is kept as
    /// sent: a plugin's own multi-line output (a test's failure lines) must
    /// keep its newlines.
    pub bound: bool,
    /// The process exit the chain's innermost text frame carries, as a
    /// [`RemoteProcessFailed`](hplugin::error::RemoteProcessFailed) of its
    /// text: a run failure's.
    pub exit: Option<Exit>,
}

/// The chain the other side sent, rebuilt: `typed` (or, without one, the
/// innermost frame as a plain message), with `chain.causes` beneath it and
/// each of `chain.frames` added over it as a context, innermost first. The
/// host's chain printer then renders it as it renders a builtin's chain.
///
/// With `how.exit`, the innermost text frame is a
/// [`RemoteProcessFailed`](hplugin::error::RemoteProcessFailed) of its text
/// (the innermost cause, else the innermost frame, else an empty one over the
/// typed error). An empty chain with no typed error is an error that says so
/// ([`UNSPECIFIED_ERROR`]), never a success and never one with no text.
///
/// Every decode of an error from the other side over today's interface ends
/// here, so this is where the chain is held to its caps: each of `frames` and
/// `causes` keeps at most [`CHAIN_FRAMES_CAP`] frames (the outermost half and
/// the innermost half, a typed [`FramesElided`] between them), and their texts
/// come to at most [`CHAIN_BYTES_CAP`] bytes in all.
pub fn rebuild_chain(typed: Option<TypedError>, chain: ChainFrames, how: Rebuild) -> anyhow::Error {
    let Rebuild { bound, mut exit } = how;
    let ChainFrames { frames, causes } = chain;
    let text = |s: String| {
        if bound {
            let mut cut = false;
            hcore::diagnostic::bound_text(&s, hcore::diagnostic::MESSAGE_CAP, &mut cut)
        } else {
            s
        }
    };
    let (mut frames, mut causes) = (capped_links(frames, text), capped_links(causes, text));
    cap_link_bytes(&mut frames, &mut causes);
    let mut push = |below: Option<anyhow::Error>, link: Link| -> anyhow::Error {
        let t = match link {
            Link::Text(t) => t,
            // The marker never takes the exit: an elided list has innermost
            // frames under it. It goes over a nested level, so each list's
            // marker is the only one on its level and is found as itself
            // ([`ErrorFrame::downcast_ref`]).
            Link::Elided(count) => {
                let m = FramesElided { count };
                return match below {
                    None => anyhow::Error::new(m),
                    Some(e) => hcore::hmemoizer::nest(e).context(m),
                };
            }
        };
        match (below, exit.take()) {
            (None, None) => anyhow::Error::msg(t),
            (None, Some(x)) => anyhow::Error::new(hplugin::error::RemoteProcessFailed::new(t, x)),
            (Some(e), None) => e.context(t),
            (Some(e), Some(x)) => e.context(hplugin::error::RemoteProcessFailed::new(t, x)),
        }
    };
    let mut err = causes
        .into_iter()
        .rev()
        .fold(None, |below, c| Some(push(below, c)));
    if let Some(t) = typed {
        err = Some(t.over(err));
    }
    let err = frames
        .into_iter()
        .rev()
        .fold(err, |below, f| Some(push(below, f)));
    match (err, exit) {
        (Some(e), None) => e,
        (Some(e), Some(x)) => e.context(hplugin::error::RemoteProcessFailed::new(String::new(), x)),
        (None, None) => anyhow::Error::msg(UNSPECIFIED_ERROR),
        (None, Some(x)) => {
            anyhow::Error::new(hplugin::error::RemoteProcessFailed::new(String::new(), x))
        }
    }
}

/// The text of an error the other side sent with no frame and no typed
/// error: a failure that said nothing is still a failure.
pub const UNSPECIFIED_ERROR: &str = "unspecified error: the plugin seam carried no text";

/// The most frames [`rebuild_chain`] keeps of each of a chain's lists (its
/// frames, its causes): the outermost half and the innermost half. The fold
/// nests one context per frame, and dropping a nested context recurses, so
/// the count is what bounds the stack. 64 is far over any chain heph or a
/// plugin builds (a deep one is tens of frames).
pub const CHAIN_FRAMES_CAP: usize = 64;

/// The most bytes [`rebuild_chain`] keeps of a chain's texts in all: the
/// failure log tail's cap
/// ([`TAIL_MAX_BYTES`](hcore::failure_log::TAIL_MAX_BYTES)), so an untyped
/// chain (a plugin's own multi-line output, kept as sent) keeps as much as a
/// log tail does. A bounded chain is under it already:
/// [`CHAIN_FRAMES_CAP`] × 2 lists × [`MESSAGE_CAP`](hcore::diagnostic::MESSAGE_CAP).
pub const CHAIN_BYTES_CAP: usize = hcore::failure_log::TAIL_MAX_BYTES;

/// One link of a chain [`rebuild_chain`] puts back.
pub(crate) enum Link {
    Text(String),
    /// [`FramesElided`] of this many frames.
    Elided(usize),
}

/// `list`'s texts through `text`, held to [`CHAIN_FRAMES_CAP`]: over it, the
/// outermost and innermost halves with the count left out between them.
/// Only the kept texts are passed to `text`.
pub(crate) fn capped_links(list: Vec<String>, text: impl Fn(String) -> String) -> Vec<Link> {
    let n = list.len();
    if n <= CHAIN_FRAMES_CAP {
        return list.into_iter().map(|s| Link::Text(text(s))).collect();
    }
    let keep = CHAIN_FRAMES_CAP / 2;
    let elided = n - 2 * keep;
    let mut it = list.into_iter();
    let mut out = Vec::with_capacity(CHAIN_FRAMES_CAP + 1);
    out.extend(it.by_ref().take(keep).map(|s| Link::Text(text(s))));
    out.push(Link::Elided(elided));
    out.extend(it.skip(elided).map(|s| Link::Text(text(s))));
    out
}

/// Holds the texts of `frames` and `causes` to [`CHAIN_BYTES_CAP`] in all:
/// over it, each text is cut to an equal share at a character boundary, an
/// ellipsis marking the cut. Every frame stays, so the chain's shape does.
pub(crate) fn cap_link_bytes(frames: &mut [Link], causes: &mut [Link]) {
    let texts = || frames.iter().chain(causes.iter());
    let (total, n) = texts().fold((0usize, 0usize), |(b, n), l| match l {
        Link::Text(t) => (b.saturating_add(t.len()), n + 1),
        Link::Elided(_) => (b, n),
    });
    if total <= CHAIN_BYTES_CAP || n == 0 {
        return;
    }
    let share = (CHAIN_BYTES_CAP / n).saturating_sub('…'.len_utf8());
    for l in frames.iter_mut().chain(causes.iter_mut()) {
        if let Link::Text(t) = l
            && t.len() > share
        {
            let mut at = share;
            while !t.is_char_boundary(at) {
                at -= 1;
            }
            t.truncate(at);
            t.push('…');
        }
    }
}

/// Without a message of today's interface, so that they outlive it.
#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hmemoizer::{MultiError, downcast_chain_ref, frames, nest};
    use hplugin::diagnostic::{Stage, find_diagnostic};
    use hplugin::error::{is_cancelled, process_exit};

    fn diag() -> Diagnostic {
        Diagnostic::new(Stage::Eval, "bad option")
    }

    fn ring() -> CycleError {
        CycleError {
            path: vec![hmodel::htaddr::parse_addr("//p:a").expect("addr")],
        }
    }

    fn texts(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Each of `e`'s frames' own text, outermost first: what `{:#}` joins.
    fn chain_texts(e: &anyhow::Error) -> Vec<String> {
        frames(e).iter().map(|f| f.error().to_string()).collect()
    }

    fn split(frames: &[&str], causes: &[&str]) -> ChainFrames {
        ChainFrames {
            frames: texts(frames),
            causes: texts(causes),
        }
    }

    /// `chain_frames` splits a chain at its typed frame, found by a typed
    /// downcast, into the frames above it and the causes below it, each one
    /// frame's own text: through a memoizer-shared error, a frame that holds
    /// `": "` or embeds the typed error's text kept whole (it says it twice,
    /// U44), an empty frame kept, and no frames when the typed error is
    /// outermost. Without a typed frame on the walk (an aggregate holding
    /// it), or without a typed error asked for, it is the whole chain.
    #[test]
    fn chain_frames_splits_at_the_typed_frame() {
        let nested = nest(
            anyhow::anyhow!("io: refused")
                .context(diag())
                .context("inner"),
        )
        .context("outer");
        assert_eq!(
            chain_frames(&nested, Some(Typed::Diagnostic)),
            split(&["outer", "inner"], &["io: refused"])
        );
        let colon = anyhow::anyhow!("io: refused")
            .context("")
            .context(diag())
            .context("a: b")
            .context("");
        assert_eq!(
            chain_frames(&colon, Some(Typed::Diagnostic)),
            split(&["", "a: b"], &["", "io: refused"])
        );
        let embedding = anyhow::Error::new(diag()).context(format!("wrapping: {}", diag()));
        assert_eq!(
            chain_frames(&embedding, Some(Typed::Diagnostic)),
            split(&["wrapping: bad option"], &[])
        );
        assert_eq!(
            chain_frames(&anyhow::Error::new(diag()), Some(Typed::Diagnostic)),
            split(&[], &[])
        );
        let cancel = anyhow::Error::new(CancelledError).context("waiting");
        assert_eq!(
            chain_frames(&cancel, Some(Typed::Cancelled)),
            split(&["waiting"], &[])
        );
        assert_eq!(
            chain_frames(&cancel, None),
            split(&["waiting", "cancelled"], &[]),
            "no typed error asked for: the whole chain"
        );
        let multi =
            anyhow::Error::new(MultiError(vec![anyhow::Error::new(ring())])).context("fanout");
        assert_eq!(
            chain_frames(&multi, Some(Typed::Cycle)),
            ChainFrames {
                frames: chain_texts(&multi),
                causes: Vec::new(),
            },
            "an aggregate holding it: the whole chain"
        );
    }

    /// A cycle and a cancel are what the error is, whatever else is on it, and
    /// a text that reads like one is neither.
    #[test]
    fn what_an_error_crosses_as() {
        let cycle = anyhow::Error::new(ring()).context("get");
        assert!(is_cycle(&cycle) && is_cycle(&nest(cycle).context("outer")));
        let waited = anyhow::Error::new(WaitCycle).context(diag());
        assert_eq!(Typed::of(&waited), Some(Typed::Cycle));
        let stopped = anyhow::Error::new(CancelledError).context(diag());
        assert_eq!(Typed::of(&stopped), Some(Typed::Cancelled));
        let diagnosed = anyhow::Error::new(diag()).context("get");
        assert_eq!(Typed::of(&diagnosed), Some(Typed::Diagnostic));
        let text = anyhow::anyhow!("{}", ring());
        assert!(!is_cycle(&text));
        assert_eq!(Typed::of(&text), None);
    }

    /// Frame for frame, an empty one too, with the typed error as itself.
    #[test]
    fn a_chain_comes_back_around_its_typed_error() {
        let around = |typed: anyhow::Error| typed.context("").context("a: b").context("outer");
        let below = || anyhow::anyhow!("io: refused").context("");
        let back = |sent: &anyhow::Error, typed: Option<(Typed, TypedError)>| {
            let (as_, typed) = typed.unzip();
            let back = rebuild_chain(typed, chain_frames(sent, as_), Rebuild::default());
            assert_eq!(chain_texts(&back), chain_texts(sent), "{sent:#}");
            back
        };
        let sent = around(below().context(diag()));
        let got = back(
            &sent,
            Some((Typed::Diagnostic, TypedError::Diagnostic(diag()))),
        );
        assert_eq!(find_diagnostic(&got), Some(&diag()));

        let sent = around(below().context(ring()));
        let got = back(&sent, Some((Typed::Cycle, TypedError::Cycle(ring()))));
        let path = downcast_chain_ref::<CycleError>(&got).map(|c| &c.path);
        assert_eq!(path, Some(&ring().path));

        let sent = around(anyhow::Error::new(CancelledError));
        let got = back(&sent, Some((Typed::Cancelled, TypedError::Cancelled)));
        assert!(is_cancelled(&got));

        let got = back(&around(below()), None);
        assert_eq!(Typed::of(&got), None);
    }

    /// The exit is the innermost text's, and a chain without a text gets one
    /// for it.
    #[test]
    fn an_exit_stays_with_the_innermost_text() {
        let how = Rebuild {
            exit: Some(Exit::Code(3)),
            ..Default::default()
        };
        for (typed, chain, says) in [
            (
                false,
                split(&["outer", "exit: 3"], &[]),
                &["outer", "exit: 3"][..],
            ),
            (
                true,
                split(&["outer"], &["exit: 3"]),
                &["outer", "bad option", "exit: 3"],
            ),
            (true, split(&[], &[]), &["", "bad option"]),
            (false, split(&[], &[]), &[""]),
        ] {
            let typed = typed.then(|| TypedError::Diagnostic(diag()));
            let back = rebuild_chain(typed, chain, how);
            assert_eq!(process_exit(&back), Some(Exit::Code(3)));
            assert_eq!(chain_texts(&back), says);
        }
        let nothing = ChainFrames::default().rebuild();
        assert_eq!(chain_texts(&nothing), [UNSPECIFIED_ERROR]);
    }

    /// Each list keeps its ends around a marker, and all texts together keep
    /// to the cap, cut between characters. Bounded, a text is escaped too.
    #[test]
    fn a_chain_is_held_to_its_caps() {
        let many = |tag: &str| {
            (0..CHAIN_FRAMES_CAP + 3)
                .map(|i| format!("{tag}{i}"))
                .collect()
        };
        let chain = ChainFrames {
            frames: many("f"),
            causes: many("c"),
        };
        let back = rebuild_chain(
            Some(TypedError::Diagnostic(diag())),
            chain,
            Rebuild::default(),
        );
        let walked = frames(&back);
        let elided = walked
            .iter()
            .filter_map(|f| f.downcast_ref::<FramesElided>());
        assert_eq!(elided.map(|m| m.count).collect::<Vec<_>>(), [3, 3]);
        assert_eq!(walked.len(), 2 * (CHAIN_FRAMES_CAP + 1) + 1);
        let shown = chain_texts(&back);
        assert_eq!(shown.first().map(String::as_str), Some("f0"));
        assert_eq!(shown.last(), Some(&format!("c{}", CHAIN_FRAMES_CAP + 2)));

        let wide = vec!["é".repeat(CHAIN_BYTES_CAP / 2); 3];
        let back = ChainFrames::untyped(wide).rebuild();
        let shown = chain_texts(&back);
        assert_eq!(shown.len(), 3);
        assert!(shown.iter().map(String::len).sum::<usize>() <= CHAIN_BYTES_CAP);
        assert!(shown.iter().all(|t| t.ends_with("é…")));

        let how = Rebuild {
            bound: true,
            ..Default::default()
        };
        let red = || ChainFrames::one("\x1b[31mred".to_owned());
        assert_eq!(rebuild_chain(None, red(), how).to_string(), "\\x1b[31mred");
        assert_eq!(red().rebuild().to_string(), "\x1b[31mred");
    }
}
