//! heph's typed errors, in the arms of the protocol's `Error`: see [`ErrorMessage`].

use super::{diagnostic_from_pb, diagnostic_to_pb, diagnostic_words};
use crate::agree::{Lacking, Reason, TargetLacks};
use crate::chain::{ChainFrames, Rebuild, rebuild_chain};
use crate::convert::addr::{addr_from_pb, addr_to_pb, check_addr};
use crate::convert::unless_empty;
use crate::feature::{self, Features, Side, Why};
use crate::limits::{ERROR_CYCLE_MAX, ERROR_TEXT_MAX_BYTES};
use crate::protocol::{features, pb};
use crate::session::error::{Arm, Blank, ErrorMessage, Link, Parts, Words, to_message_with};
use buffa::{EnumValue, Message as _};
use hcore::diagnostic::{MESSAGE_CAP, bound_text, is_terminal_control};
use hcore::hmemoizer::{ErrorFrame, MultiError, WaitCycle, find, frames, only_where};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::error::{
    CancelledError, CycleError, Exit, ProcessFailed, RemoteProcessFailed, TargetFailure,
    is_cancelled, process_exit,
};
use pb::error::Typed;
use std::error::Error as StdError;

/// The other side made a call that needed a feature which one side lacks.
///
/// [`feature::Absent`] is the same error on the side that refused the call. This type names the
/// feature by a string, because the side that reads it may be older than the feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingFeature {
    pub feature: String,
    /// `None`: the connection between the two sides cannot carry the feature.
    pub lacks: Option<Side>,
    /// What does not work without it, in the words of the side that knows it.
    pub message: Option<String>,
}

impl std::fmt::Display for MissingFeature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            feature: name,
            lacks,
            message,
        } = self;
        if let Some(message) = message {
            return f.write_str(message);
        }
        let known = features::ALL.iter().find(|feature| feature.name == name);
        match (known, lacks) {
            (Some(feature), None) => write!(f, "{}", absent(feature, Why::HostCannotCarry)),
            (Some(feature), Some(side)) if feature.side == *side => {
                write!(f, "{}", absent(feature, Why::Predates))
            }
            (_, Some(Side::Heph)) => write!(f, "this heph has no `{name}`"),
            (_, Some(Side::Plugin)) => write!(f, "the plugin has no `{name}`"),
            (None, None) => write!(f, "the plugin's connection cannot carry `{name}`"),
        }
    }
}

impl StdError for MissingFeature {}

fn absent(feature: &'static feature::Feature, why: Why) -> feature::Absent {
    feature::Absent { feature, why }
}

/// A cycle whose path nobody knows.
static UNNAMED: CycleError = CycleError::new(Vec::new());

impl ErrorMessage for pb::Error {
    type Typed = Typed;

    /// In the order that the schema gives.
    const ARMS: &'static [Arm<Typed>] = &[
        cycle,
        cancelled,
        missing_feature,
        diagnostic,
        // A failure with a known exit comes before a failure without one.
        process_failed_with_exit,
        any_process_failed,
    ];

    fn from_parts(parts: Parts<Typed>) -> Self {
        let Parts {
            frames,
            typed,
            causes,
        } = parts;
        Self {
            frames,
            causes,
            typed,
            __buffa_unknown_fields: Default::default(),
        }
    }

    fn into_parts(self) -> Parts<Typed> {
        let Self {
            frames,
            causes,
            typed,
            __buffa_unknown_fields: _,
        } = self;
        Parts {
            frames,
            typed,
            causes,
        }
    }

    fn raise(typed: Typed, causes: Option<anyhow::Error>) -> Option<anyhow::Error> {
        match typed {
            Typed::Diagnostic(d) => match diagnostic_from_pb(*d) {
                Some(d) => Some(over(causes, d)),
                None => causes,
            },
            Typed::Cycle(c) => {
                let pb::error::Cycle {
                    path,
                    __buffa_unknown_fields: _,
                } = *c;
                let path = path_from_pb(path);
                Some(over(causes, CycleError::new(path)))
            }
            Typed::Cancelled(_) => Some(over(causes, CancelledError)),
            Typed::ProcessFailed(p) => Some(raise_process_failed(*p, causes)),
            Typed::Absent(a) => raise_absent(*a, causes),
        }
    }

    fn words(typed: &mut Typed) -> Words<'_> {
        match typed {
            Typed::Diagnostic(d) => diagnostic_words(d),
            Typed::Cycle(c) => {
                let pb::error::Cycle {
                    path,
                    __buffa_unknown_fields: _,
                } = &**c;
                let bytes: usize = path.iter().map(addr_bytes).sum();
                Words {
                    // A path that is too long is dropped, so it takes no room from the other texts.
                    whole: if bytes > ERROR_TEXT_MAX_BYTES {
                        0
                    } else {
                        bytes
                    },
                    ..Default::default()
                }
            }
            Typed::Cancelled(_) => Words::default(),
            Typed::ProcessFailed(p) => {
                let pb::error::ProcessFailed {
                    status,
                    exit: _,
                    message,
                    __buffa_unknown_fields: _,
                } = &mut **p;
                Words {
                    texts: status.iter_mut().chain(message).collect(),
                    whole: 0,
                }
            }
            Typed::Absent(a) => {
                let pb::error::Absent {
                    feature,
                    lacks: _,
                    message,
                    __buffa_unknown_fields: _,
                } = &mut **a;
                Words {
                    texts: feature.iter_mut().chain(message).collect(),
                    whole: 0,
                }
            }
        }
    }

    /// Uses [`frames`], which also walks into an error that a memoizer shares.
    ///
    /// An aggregate is one link. Its members are separate failures and not a chain, and its text
    /// has them all. When every member is a cancellation, or every member is a cycle, the aggregate
    /// counts as one too, and an extra link after it says so.
    fn links(error: &anyhow::Error) -> Vec<Link<'_>> {
        let walked = frames(error);
        let mut links: Vec<_> = walked
            .iter()
            .map(|frame| Link::new(frame.level(), frame.error()))
            .collect();
        if links.iter().any(|link| is_cycle(link) || is_cancel(link)) {
            return links;
        }
        let mut numbered = links.iter().enumerate();
        if let Some((at, sum)) = numbered.find_map(|(at, link)| Some((at, sums_up(link)?))) {
            links.insert(at + 1, Link::new(error, sum));
        }
        links
    }
}

/// [`ErrorMessage::ARMS`] without the diagnostic.
const FROM_HEPH: &[Arm<Typed>] = &[
    cycle,
    cancelled,
    missing_feature,
    process_failed_with_exit,
    any_process_failed,
];

/// The message for `error`, when heph answers a plugin's call with it. A diagnostic in it is sent as
/// text. If it were typed, the plugin's own failure would carry it back, and heph would show it as
/// the plugin's.
///
/// `blank` removes what this plugin must not read. The name of a feature stays, because heph and the
/// plugin act on it.
pub fn error_from_heph(
    error: &anyhow::Error,
    features: &Features,
    blank: Option<Blank<'_>>,
) -> pb::Error {
    let Some(blank) = blank else {
        return to_message_with(error, features, FROM_HEPH, None);
    };
    let but_names = |text: &mut String| {
        if !features::ALL.iter().any(|feature| feature.name == text) {
            blank(text);
        }
    };
    to_message_with(error, features, FROM_HEPH, Some(&but_names))
}

/// [`error_from_heph`] as bytes. heph's end of a session writes its errors with this.
pub fn write_from_heph(error: &anyhow::Error, features: &Features) -> Vec<u8> {
    error_from_heph(error, features, None).encode_to_vec()
}

/// `error` as the context of `causes`, or `error` alone if there are none.
fn over<E: StdError + Send + Sync + 'static>(
    causes: Option<anyhow::Error>,
    error: E,
) -> anyhow::Error {
    match causes {
        None => anyhow::Error::new(error),
        Some(causes) => causes.context(error),
    }
}

/// For an error that holds other failures: the cycle or the cancellation that it amounts to, if any.
/// The error's own type does not say so.
fn sums_up<'e>(link: &Link<'e>) -> Option<&'e (dyn StdError + 'static)> {
    if let Some(failure) = link.downcast_ref::<TargetFailure>() {
        return failure.record.cancelled.then_some(&CancelledError as _);
    }
    let MultiError(members) = link.downcast_ref()?;
    if members.is_empty() {
        return None;
    }
    let cycle = |f: ErrorFrame<'_>| {
        f.downcast_ref::<CycleError>().is_some() || f.downcast_ref::<WaitCycle>().is_some()
    };
    if members.iter().all(|member| only_where(member, &cycle)) {
        let first = members.iter().find_map(find::<CycleError>);
        return Some(first.unwrap_or(&UNNAMED));
    }
    let stopped = members.iter().all(is_cancelled);
    stopped.then_some(&CancelledError as _)
}

fn is_cycle(link: &Link<'_>) -> bool {
    link.downcast_ref::<CycleError>().is_some() || link.downcast_ref::<WaitCycle>().is_some()
}

fn is_cancel(link: &Link<'_>) -> bool {
    link.downcast_ref::<CancelledError>().is_some()
}

fn cycle(link: &Link<'_>) -> Option<Typed> {
    if !is_cycle(link) {
        return None;
    }
    // A refused wait names no target.
    let path = link
        .downcast_ref()
        .map_or(&[][..], |c: &CycleError| &c.path);
    // Sending an error must not fail, so an address that can't be sent is left out of the path.
    let right = path.iter().filter(|a| addr_to_pb(a).is_ok()).cloned();
    let cycle = pb::error::Cycle {
        path: cut_path(path.len(), right)
            .iter()
            .filter_map(|a| addr_to_pb(a).ok())
            .collect(),
        __buffa_unknown_fields: Default::default(),
    };
    Some(cycle.into())
}

fn cancelled(link: &Link<'_>) -> Option<Typed> {
    is_cancel(link).then(|| pb::error::Cancelled::default().into())
}

/// The feature that a failed call needed and that is off. Either the call was refused, or the other
/// side said so. `None` for a failure of another target or another plugin, and for an error that has
/// a [`TargetLacks`] already, because neither is about this plugin.
#[must_use]
pub fn lacking(error: &anyhow::Error) -> Option<Lacking> {
    if find::<TargetFailure>(error).is_some() || find::<TargetLacks>(error).is_some() {
        return None;
    }
    if let Some(absent) = error.downcast_ref::<feature::Absent>() {
        return Some((*absent).into());
    }
    let missing = find::<MissingFeature>(error)?;
    Some(Lacking {
        feature: missing.feature.clone(),
        reason: match missing.lacks {
            Some(Side::Heph) => Reason::HephLacksFeature,
            Some(Side::Plugin) => Reason::PluginLacksFeature,
            None => Reason::HostLacksFeature,
        },
        upgrade: missing.lacks,
        text: missing.to_string(),
    })
}

/// `error` without the link whose text [`lacking`] gave. It is for a caller that shows that text
/// above the rest. `None`: the error has no other link.
///
/// The link is found by its type. An aggregate that has the missing feature in one of its failures
/// stays as it is.
#[must_use]
pub fn without_missing(error: anyhow::Error) -> Option<anyhow::Error> {
    let links = frames(&error);
    let is_missing = |link: &ErrorFrame<'_>| link.downcast_ref::<MissingFeature>().is_some();
    let Some(at) = links.iter().position(is_missing) else {
        return Some(error);
    };
    let around = links.iter().enumerate().filter(|(i, _)| *i != at);
    let around: Vec<_> = around.map(|(_, link)| link.error().to_string()).collect();
    if around.is_empty() {
        return None;
    }
    let chain = ChainFrames {
        frames: around,
        causes: Vec::new(),
    };
    let exit = process_exit(&error);
    Some(rebuild_chain(None, chain, Rebuild { bound: false, exit }))
}

/// The missing feature of a [`TargetLacks`], which heph has already refused a target for.
fn refused(link: &Link<'_>) -> Option<MissingFeature> {
    let refused = link.downcast_ref::<TargetLacks>()?;
    let lacks = match refused.reason {
        Reason::HephLacksFeature | Reason::PluginLacksFeature => Some(refused.upgrade?),
        Reason::HostLacksFeature => None,
        _ => return None,
    };
    Some(MissingFeature {
        feature: refused.feature.clone(),
        lacks,
        message: Some(refused.message.clone()),
    })
}

fn missing_feature(link: &Link<'_>) -> Option<Typed> {
    let known = link.downcast_ref::<MissingFeature>().cloned();
    let missing = match known.or_else(|| refused(link)) {
        Some(missing) => missing,
        None => {
            let absent = link.context_ref::<feature::Absent>()?;
            let lacks = match absent.why {
                Why::Predates | Why::LeftOut => Some(absent.feature.side),
                Why::OtherPredates => Some(absent.feature.side.other()),
                Why::HostCannotCarry => None,
                // Neither side is too old, so the advice to upgrade would be wrong. The typed arm
                // can't say that, but the error's text does.
                Why::Differs | Why::Switch(_) | Why::NotImplemented => return None,
            };
            MissingFeature {
                feature: absent.feature.name.to_owned(),
                lacks,
                message: Some(absent.to_string()),
            }
        }
    };
    let MissingFeature {
        feature,
        lacks,
        message,
    } = missing;
    let side = |side| match side {
        Side::Heph => pb::Side::Heph,
        Side::Plugin => pb::Side::Plugin,
    };
    let absent = pb::error::Absent {
        feature: Some(shown(&feature)),
        lacks: lacks.map(side).map(Into::into),
        message: message.as_deref().map(shown),
        __buffa_unknown_fields: Default::default(),
    };
    Some(absent.into())
}

/// Without a feature's name, only the message is left, as a plain error.
fn raise_absent(absent: pb::error::Absent, causes: Option<anyhow::Error>) -> Option<anyhow::Error> {
    let pb::error::Absent {
        feature,
        lacks,
        message,
        __buffa_unknown_fields: _,
    } = absent;
    let message = message.filter(|m| !m.trim().is_empty()).map(|m| shown(&m));
    let Some(feature) = feature.as_deref().and_then(unless_empty) else {
        return match message {
            Some(message) => Some(crate::session::error::over(causes, message)),
            None => causes,
        };
    };
    let lacks = match lacks {
        Some(EnumValue::Known(pb::Side::Heph)) => Some(Side::Heph),
        Some(EnumValue::Known(pb::Side::Plugin)) => Some(Side::Plugin),
        Some(EnumValue::Known(pb::Side::SIDE_UNSPECIFIED) | EnumValue::Unknown(_)) | None => None,
    };
    let missing = MissingFeature {
        feature: shown(&feature),
        lacks,
        message,
    };
    Some(over(causes, missing))
}

fn diagnostic(link: &Link<'_>) -> Option<Typed> {
    let d = link.downcast_ref::<Diagnostic>()?;
    // The other side drops a diagnostic without a message, and the link's text would go with it.
    let says = !d.message.trim().is_empty();
    says.then(|| diagnostic_to_pb(d).into())
}

fn process_failed_with_exit(link: &Link<'_>) -> Option<Typed> {
    let failed = process_failed(link)?;
    failed.exit.is_set().then(|| failed.into())
}

fn any_process_failed(link: &Link<'_>) -> Option<Typed> {
    process_failed(link).map(Into::into)
}

fn process_failed(link: &Link<'_>) -> Option<pb::error::ProcessFailed> {
    let (status, exit, message) = if let Some(failed) = link.downcast_ref::<ProcessFailed>() {
        take_apart!(let ProcessFailed { status, exit } = failed);
        (unless_empty(status), *exit, None)
    } else if let Some(failed) = link.downcast_ref::<RemoteProcessFailed>() {
        take_apart!(let RemoteProcessFailed { message, exit } = failed);
        (None, Some(*exit), Some(message.clone()))
    } else {
        // The exit of an aggregate is the exit of its first member that has one.
        let multi = link.downcast_ref::<MultiError>()?;
        let exit = multi.0.iter().find_map(process_exit)?;
        (None, Some(exit), Some(multi.to_string()))
    };
    Some(pb::error::ProcessFailed {
        status,
        exit: exit.map(exit_to_pb).into(),
        message,
        __buffa_unknown_fields: Default::default(),
    })
}

fn raise_process_failed(
    failed: pb::error::ProcessFailed,
    causes: Option<anyhow::Error>,
) -> anyhow::Error {
    let pb::error::ProcessFailed {
        status,
        exit,
        message,
        __buffa_unknown_fields: _,
    } = failed;
    let exit = exit.into_option().and_then(exit_from_pb);
    match (message, exit) {
        (Some(message), Some(exit)) => over(causes, RemoteProcessFailed::new(message, exit)),
        // heph has no error type for a process failure with its own message and no known exit.
        (Some(message), None) => crate::session::error::over(causes, message),
        (None, exit) => over(causes, ProcessFailed::new(status.unwrap_or_default(), exit)),
    }
}

pub fn exit_to_pb(exit: Exit) -> pb::ExitStatus {
    use pb::exit_status::Status;
    pb::ExitStatus {
        status: Some(match exit {
            Exit::Code(code) => Status::Code(code),
            Exit::Signal(signal) => Status::Signal(signal),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None`: the message doesn't say how the process ended.
pub fn exit_from_pb(exit: pb::ExitStatus) -> Option<Exit> {
    use pb::exit_status::Status;
    let pb::ExitStatus {
        status,
        __buffa_unknown_fields: _,
    } = exit;
    Some(match status? {
        Status::Code(code) => Exit::Code(code),
        Status::Signal(signal) => Exit::Signal(signal),
    })
}

/// Corrects `error`, with which `plugin` failed a call that heph made at `stage`. `addr` is the
/// target of the call, if it was about one target. Every such error goes through here before
/// anything else sees it.
///
/// A diagnostic gets that stage and that plugin, whatever the plugin wrote there, so no plugin can
/// present its failure as another's. A cycle that names no target gets `addr` as its path, because
/// nothing more is known.
pub fn failed_call(
    mut error: anyhow::Error,
    stage: Stage,
    plugin: &str,
    addr: Option<&Addr>,
) -> anyhow::Error {
    if let Some(d) = error.downcast_mut::<Diagnostic>() {
        d.stage = stage;
        d.plugin = Some(plugin.to_owned());
    }
    if let Some(cycle) = error.downcast_mut::<CycleError>()
        && cycle.path.is_empty()
    {
        cycle.path.extend(addr.cloned());
    }
    error
}

/// `text`, escaped and cut in the same way as a diagnostic's message.
fn shown(text: &str) -> String {
    bound_text(text, MESSAGE_CAP, &mut false)
}

fn path_from_pb(path: Vec<pb::Addr>) -> Vec<Addr> {
    let sent = path.len();
    let right = path.into_iter().filter_map(|a| addr_from_pb(a).ok());
    cut_path(sent, right)
}

/// A path of `sent` addresses, of which `right` are the valid ones. A path with a gap would name
/// edges that aren't there. So a path that can't be kept whole becomes its first valid address.
fn cut_path(sent: usize, right: impl Iterator<Item = Addr>) -> Vec<Addr> {
    let mut path: Vec<Addr> = right.take(ERROR_CYCLE_MAX).filter(can_be_shown).collect();
    let bytes: usize = path.iter().map(text_bytes).sum();
    if path.len() < sent || bytes > ERROR_TEXT_MAX_BYTES {
        path.truncate(1);
    }
    path
}

fn texts(a: &Addr) -> impl Iterator<Item = &str> {
    let args = a.args.iter().flat_map(|(k, v)| [k.as_str(), v.as_str()]);
    [a.package.as_str(), a.name.as_str()]
        .into_iter()
        .chain(args)
}

fn addr_bytes(a: &pb::Addr) -> usize {
    let pb::Addr {
        package,
        name,
        args,
        __buffa_unknown_fields: _,
    } = a;
    let args = args.iter().flat_map(|(k, v)| [k, v]);
    args.chain(package).chain(name).map(String::len).sum()
}

fn text_bytes(a: &Addr) -> usize {
    texts(a).map(str::len).sum()
}

/// An address is printed to a terminal unescaped, so it must hold no control characters. It must
/// also be one that a user can type.
fn can_be_shown(a: &Addr) -> bool {
    let acts = |c: char| c.is_control() || is_terminal_control(c);
    text_bytes(a) <= MESSAGE_CAP
        && !texts(a).any(|text| text.chars().any(acts))
        && check_addr(a).is_ok()
}

#[cfg(test)]
mod tests;
