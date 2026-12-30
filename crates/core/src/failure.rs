//! The compact record of one failure: what every renderer, `--json` and the
//! failure slot read, in place of the error chain it was made from.
//!
//! The engine builds it once, when it records a culprit, through one choke
//! point (`engine::failure_record::compact`) that scrubs secrets out of every
//! text and only then cuts it to the caps here. What the record keeps is
//! small and fixed (I8): no log text (a [`LogRef`] says where the log is), no
//! error chain, each text within its cap and the whole within
//! [`RECORD_CAP`].
//!
//! Lives in `hcore` because it rides the event wire (`ResultEnd`, as
//! [`LeftBehindData`] does) and `crates/tui` renders it with no engine
//! dependency.
//!
//! **Never hashed** (I1): no type here implements `Hash`, so nothing about a
//! failure reaches a def hash, `hashin` or a cache key. The `compile_fail`
//! doctest holding this is `failure_record_has_no_hash` in
//! `hplugin::diagnostic` (this package is named `core`, which a doctest here
//! cannot name).

use crate::diagnostic::Diagnostic;
use crate::events::{CredentialRefreshData, LeftBehindData, TimedOutData};
use serde::{Deserialize, Serialize};

/// The most bytes one cause ([`FailureRecord::causes`]) keeps.
pub const CAUSE_CAP: usize = 512;
/// The most causes a record keeps, in input order; the rest are counted in
/// [`FailureRecord::more_causes`].
pub const CAUSES_CAP: usize = 16;
/// The most bytes of text a whole record holds ([`FailureRecord::text_len`]):
/// past the per-field caps, causes are dropped from the end, then the
/// snippet, until it fits. Also the cap on [`LogRef::memory_tail`].
pub const RECORD_CAP: usize = 8 * 1024;

/// One failure, compacted. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    /// The culprit target (`//pkg:name`); `None` for a file culprit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// The culprit file, workspace-relative, when the culprit is a source
    /// file a provider reported as not evaluating (e.g. `d/BUILD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The address the failure was reached through: the culprit itself, or
    /// for a file culprit, the address whose lookup evaluated the file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub entry: String,
    /// What is wrong, at which stage, where and what to do: the failure's own
    /// diagnostic when it raised one, else one made from its cause.
    pub diagnostic: Diagnostic,
    /// The diagnostic's location names the culprit file itself
    /// ([`file`](Self::file)). Set where the record is made, from the two
    /// paths as the engine resolved them, before either is scrubbed or
    /// capped; never worked out by a reader from their text. A renderer
    /// whose header names the file leaves out an `at <file>` row for a
    /// location with no line. False for a target culprit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub location_is_culprit_file: bool,
    /// What the message rests on, each its own cause: an aggregate
    /// failure's members, one line each, or the frames under the failure's
    /// own diagnostic (a plugin's host-callback failure: the host's words),
    /// outermost first, each its frame's own text. The first [`CAUSES_CAP`]
    /// in order, each within [`CAUSE_CAP`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub causes: Vec<String>,
    /// How many causes were left out (`+N more`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_causes: u32,
    /// The shortest path from a requested target to the culprit, inclusive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    /// Where in the target's life it failed. Decoded leniently
    /// ([`FailedIn::lenient`]): a newer host's value never ends a reader's
    /// stream.
    #[serde(
        default,
        skip_serializing_if = "FailedIn::is_before_run",
        deserialize_with = "FailedIn::lenient"
    )]
    pub failed_in: FailedIn,
    /// The process's exit, when the failure is a process that exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitData>,
    /// The run outlasted its `timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<TimedOutData>,
    /// The message is how the process ended and nothing else: the engine
    /// said a process failure whose driver raised no diagnostic as
    /// [`process_end_message`](Self::process_end_message), with no other
    /// frame's words beside it. Set where the message is made, never read
    /// back from its text: a renderer whose header says the end leaves the
    /// message out ([`message_is_status`](Self::message_is_status)).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_is_end: bool,
    /// The message without the process end, when the engine said the end
    /// beside other frames' words (what a wrapper said about the failure: a
    /// driver's remedy, a refused write-back): those words, each frame
    /// whole, joined as the message joins them. What a renderer whose header
    /// says the end shows in place of the message. `None` when the message
    /// does not say the end, or says only it
    /// ([`message_is_end`](Self::message_is_end)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_without_end: Option<String>,
    /// A `--frozen` check's diff (generated output against the tree), as
    /// typed lines, capped like a snippet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_diff: Option<FrozenDiff>,
    /// A stop rather than a failure: a cancellation is on the chain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// The failure reached this request as another request's recorded
    /// failure, surfaced at its top (`surface_top`): its facts are that
    /// record's, carried over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub surface_top: bool,
    /// What the failed run left behind: the slot's log path, the sandbox's
    /// fate, `out/`, the `in_place` write-back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_behind: Option<LeftBehindData>,
    /// Where the run's log is; never its text, but for [`LogRef::memory_tail`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogRef>,
    /// The run's output reached a terminal while it ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streamed: bool,
    /// The targets that failed only because this one did: known once the
    /// request ends, so filled when it hands its failures out, never on the
    /// wire as the failure happens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_down: Option<TookDownData>,
    /// The engine boundary the failure crossed innermost (`get_spec`,
    /// `get_def`, `link`, `meta`, `execute`, `run`, or one of a run's own:
    /// `resolve_scratch`, `acquire_scratch`, `resolve_deferred`,
    /// `resolve_credentials`, `credentials`, `admit`), when it crossed one:
    /// what set the stage of a failure that raised no diagnostic. A name, not
    /// an enum, so a newer host's boundary never fails a reader's decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<String>,
    /// The failure is a target depending on one that does not exist: who
    /// declared the dependency, on what, and the declaration's origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_dep: Option<MissingDepData>,
    /// The failure is a family requested without a value for each of its
    /// required params: which ones, and where its values come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_unbound: Option<FamilyUnboundData>,
    /// No source of a credential the failure needed applies here: the
    /// credential and its chain's walk, one step per source, as `heph auth
    /// explain` reports it. Each step's hint is also one of the
    /// diagnostic's hints, of kind
    /// [`CredentialSource`](crate::diagnostic::HintKind::CredentialSource).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_walk: Option<CredentialWalkData>,
    /// The run was refused before its command started: a credential is
    /// presented through an endpoint on this host the run's process has to
    /// reach, and its runner said it has no route there. The message names
    /// them too, and ends with the presenter's remedy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_unreachable: Option<ClientUnreachableData>,
    /// The target needs a feature that its plugin and this heph do not have
    /// between them: which plugin, and which feature. The message says who
    /// lacks it and what to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_feature_absent: Option<PluginFeatureAbsentData>,
    /// What the run's refresh-ahead timer did before the run failed (R-D12):
    /// its `credential_refresh` events, oldest first, the last
    /// [`REFRESH_EVENTS_CAP`]. Empty for a run that armed no timer. Never
    /// material.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_refresh: Vec<CredentialRefreshData>,
}

/// The most `credential_refresh` events a record keeps
/// ([`FailureRecord::credential_refresh`]): the latest, past the cap. Their
/// text counts toward [`RECORD_CAP`] too, and a record over it sheds them,
/// oldest first, before anything else.
pub const REFRESH_EVENTS_CAP: usize = 32;

/// The bytes of text one `credential_refresh` event holds, as
/// [`FailureRecord::text_len`] counts them: its names, its files, and a
/// failure's sign-in command and remedy. Enum names and numbers are not
/// text.
fn refresh_text_len(e: &CredentialRefreshData) -> usize {
    use crate::events::{RefreshFailReason, RefreshOutcome};
    let outcome = match &e.outcome {
        RefreshOutcome::Failed { reason, remedy } => {
            remedy.iter().map(String::len).sum::<usize>()
                + match reason {
                    RefreshFailReason::LoginRequired { command } => command.len(),
                    _ => 0,
                }
        }
        _ => 0,
    };
    e.credential.len() + e.consumer.len() + e.files.iter().map(String::len).sum::<usize>() + outcome
}

/// The most sources a [`CredentialWalkData`] keeps, in chain order; the rest
/// are counted in [`CredentialWalkData::more`].
pub const WALK_SOURCES_CAP: usize = 16;

/// A run with no route to an endpoint on this host
/// ([`FailureRecord::client_unreachable`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientUnreachableData {
    /// The credential presented through the endpoint.
    pub credential: String,
    /// The presenter component serving it (`<plugin>.<local>`).
    pub component: String,
    /// What kind of endpoint: [`ClientUnreachableData::LOOPBACK`] or
    /// [`ClientUnreachableData::HELPER_SOCKET`]. Text, so a kind a newer heph
    /// adds still decodes.
    pub kind: String,
    /// The endpoint, as the message names it.
    pub endpoint: String,
    /// The runner target the run goes through.
    pub runner: String,
    /// The runner's reason.
    pub reason: String,
}

impl ClientUnreachableData {
    /// A listener on this host's loopback.
    pub const LOOPBACK: &'static str = "loopback";
    /// heph's helper socket, called back through `heph`.
    pub const HELPER_SOCKET: &'static str = "helper_socket";

    fn text_len(&self) -> usize {
        let Self {
            credential,
            component,
            kind,
            endpoint,
            runner,
            reason,
        } = self;
        credential.len()
            + component.len()
            + kind.len()
            + endpoint.len()
            + runner.len()
            + reason.len()
    }
}

/// A target that needs a feature its plugin's connection does not have
/// ([`FailureRecord::plugin_feature_absent`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFeatureAbsentData {
    /// The plugin's name in the config.
    pub plugin: String,
    /// Its version, when its manifest was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The full name of the host that the plugin runs on, if another plugin's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The feature's name.
    pub feature: String,
    /// The reason's code, `plugin_lacks_feature`: an open set.
    pub reason: String,
    /// The side whose upgrade helps, `heph` or `plugin`, if one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<String>,
}

impl PluginFeatureAbsentData {
    fn text_len(&self) -> usize {
        let Self {
            plugin,
            version,
            host,
            feature,
            reason,
            upgrade,
        } = self;
        let optional = [version, host, upgrade]
            .into_iter()
            .flatten()
            .map(String::len);
        plugin.len() + feature.len() + reason.len() + optional.sum::<usize>()
    }
}

/// A credential whose sources were all skipped ([`FailureRecord::credential_walk`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialWalkData {
    /// The credential's address.
    pub addr: String,
    /// Every source of its chain, in order, up to [`WALK_SOURCES_CAP`].
    pub sources: Vec<CredentialSourceData>,
    /// How many sources were left out past the cap.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u32,
}

/// One source of a [`CredentialWalkData`]: what it is, whether it applies
/// here, why not and what to do about it. Facts the probe states (an
/// environment variable's name, a path, a program), never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialSourceData {
    /// Its position in the chain, from 0.
    pub index: u32,
    /// The source, as `heph auth status` names it (`env(TOKEN)`).
    pub source: String,
    /// It is the one that applies here.
    pub chosen: bool,
    /// Why it was skipped; `None` for the chosen one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// What to do about the skip.
    pub hint: String,
}

impl CredentialWalkData {
    /// The bytes of text it holds, as [`FailureRecord::text_len`] counts them.
    pub fn text_len(&self) -> usize {
        self.addr.len()
            + self
                .sources
                .iter()
                .map(|s| s.source.len() + s.skipped.as_ref().map_or(0, String::len) + s.hint.len())
                .sum::<usize>()
    }
}

/// A family requested unbound ([`FailureRecord::family_unbound`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyUnboundData {
    /// The required params the address binds no value for, in name order.
    pub missing: Vec<String>,
    /// The paths and globs its `attach` entries name, sorted.
    #[serde(default)]
    pub attach: Vec<String>,
}

/// A dependency on a target that does not exist ([`FailureRecord::missing_dep`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingDepData {
    /// The target that does not exist.
    pub dep: String,
    /// The target that declared the dependency.
    pub declarer: String,
    // No origin id: an input's origin id is internal correlation and never
    // reaches a reader (O1). The record's message names the option.
}

/// The targets one culprit took down: the first few by name, in the order
/// they failed, and how many in all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TookDownData {
    pub named: Vec<String>,
    pub total: u64,
}

impl FailureRecord {
    /// A record of `diagnostic` alone, every other fact absent.
    pub fn new(diagnostic: Diagnostic) -> Self {
        Self {
            addr: None,
            file: None,
            entry: String::new(),
            diagnostic,
            location_is_culprit_file: false,
            causes: Vec::new(),
            more_causes: 0,
            path: Vec::new(),
            failed_in: FailedIn::default(),
            exit: None,
            timed_out: None,
            message_is_end: false,
            message_without_end: None,
            frozen_diff: None,
            cancelled: false,
            surface_top: false,
            left_behind: None,
            log: None,
            streamed: false,
            took_down: None,
            boundary: None,
            missing_dep: None,
            family_unbound: None,
            credential_walk: None,
            client_unreachable: None,
            plugin_feature_absent: None,
            credential_refresh: Vec::new(),
        }
    }

    /// The failure was already told on the terminal: its process failed
    /// while its output streamed there, and the wrapper that lent it the
    /// terminal printed its one line (`✗ //t · exit status 1 · heph log
    /// //t`, D6.1c) right after that output. Every renderer leaves its box
    /// out; `--json` still carries it. A failure after a streamed run (its
    /// outputs, the cache store) is not: it gets its box, without the log.
    ///
    /// What came after the exit of a process told so is not in that line,
    /// which was told before it: an `in_place` write-back on failure, a
    /// `failure_out` keep that failed, the `failure_out` matches it kept, a
    /// sandbox kept. It is told in lines of its own, never by the box (U43,
    /// superseding U37): see [`Self::told_after_exit`].
    pub fn told_streamed(&self) -> bool {
        self.streamed && self.failed_in == FailedIn::Exec && !self.cancelled
    }

    /// A failure [`told_streamed`](Self::told_streamed) that still has
    /// something to say, in lines of its own after its streamed line (U43):
    /// its `failure_out` was not kept, or its `in_place` write-back wrote
    /// fixes or says why it wrote none; or it kept `failure_out` matches, or
    /// its sandbox was out of the ordinary (kept, RUN-20/RUN-25), each read
    /// from its typed field. False for any other failure.
    pub fn told_after_exit(&self) -> bool {
        self.told_streamed()
            && self.left_behind.as_ref().is_some_and(|l| {
                l.outputs.is_some()
                    || l.sandbox.is_some()
                    || !l.outputs_not_kept.is_empty()
                    || l.fixes.as_ref().is_some_and(|f| match f {
                        crate::events::FixesData::Written { paths, .. } => !paths.is_empty(),
                        crate::events::FixesData::NotWritten { .. } => true,
                    })
            })
    }

    /// The streamed line said all there is to say: every renderer prints
    /// nothing for it ([`told_streamed`](Self::told_streamed) and not
    /// [`told_after_exit`](Self::told_after_exit)).
    pub fn told_in_full(&self) -> bool {
        self.told_streamed() && !self.told_after_exit()
    }

    /// The bytes of text the record holds, as [`RECORD_CAP`] counts them:
    /// every text it would print about the failure, the error text of what
    /// failed after the exit among it (U43). Not the path (its depth is the
    /// graph's, bounded where the request keeps it), not the paths left
    /// behind (on disk), and not the log, whose in-memory tail has a cap of
    /// its own.
    pub fn text_len(&self) -> usize {
        let d = &self.diagnostic;
        let opt = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        let frames = |f: &[String]| f.iter().map(String::len).sum::<usize>();
        let after_exit = self.left_behind.as_ref().map_or(0, |l| {
            frames(&l.outputs_not_kept)
                + match &l.fixes {
                    Some(crate::events::FixesData::NotWritten { reason, detail, .. }) => {
                        reason.len() + frames(detail)
                    }
                    Some(crate::events::FixesData::Written { .. }) | None => 0,
                }
        });
        d.message.len()
            + opt(&d.addr)
            + opt(&d.snippet)
            + opt(&d.plugin)
            + d.location.as_ref().map_or(0, |l| l.file.len())
            + d.hints.iter().map(|h| h.text.len()).sum::<usize>()
            + self.causes.iter().map(String::len).sum::<usize>()
            + opt(&self.message_without_end)
            + opt(&self.addr)
            + opt(&self.file)
            + self.entry.len()
            + self.exit.as_ref().map_or(0, |x| x.status.len())
            + self.frozen_diff.as_ref().map_or(0, FrozenDiff::text_len)
            + opt(&self.boundary)
            + self
                .missing_dep
                .as_ref()
                .map_or(0, |m| m.dep.len() + m.declarer.len())
            + self
                .credential_walk
                .as_ref()
                .map_or(0, CredentialWalkData::text_len)
            + self
                .client_unreachable
                .as_ref()
                .map_or(0, ClientUnreachableData::text_len)
            + self
                .plugin_feature_absent
                .as_ref()
                .map_or(0, PluginFeatureAbsentData::text_len)
            + self
                .credential_refresh
                .iter()
                .map(refresh_text_len)
                .sum::<usize>()
            + after_exit
    }

    /// How the failed process ended, in the words every renderer uses: its
    /// timeout (`timed out after 1s (its timeout)`), its exit (`exit status
    /// 3`) or its signal (`killed by signal 9 (SIGKILL)`). `None` when the
    /// failure is not a process that ended. A box's header, the streamed
    /// line, and the message of a process failure whose driver raised no
    /// diagnostic all say this, so no two of them can word it differently.
    pub fn process_end(&self) -> Option<String> {
        if let Some(t) = &self.timed_out {
            return Some(format!(
                "timed out after {} (its timeout)",
                crate::units::format_duration(std::time::Duration::from_millis(t.timeout_ms))
            ));
        }
        let exit = self.exit.as_ref()?;
        Some(match (exit.code, exit.signal) {
            (Some(code), _) => format!("exit status {code}"),
            (None, Some(sig)) => match signal_name(sig) {
                Some(name) => format!("killed by signal {sig} ({name})"),
                None => format!("killed by signal {sig}"),
            },
            (None, None) => exit.status.trim().to_owned(),
        })
    }

    /// The message a process failure whose driver raised no diagnostic is
    /// recorded with: [`process_end`](Self::process_end), and for an
    /// abandoned timeout [`ABANDONED`] after it. `None` when the failure is
    /// not a process that ended.
    pub fn process_end_message(&self) -> Option<String> {
        let end = self.process_end()?;
        Some(match &self.timed_out {
            Some(t) if t.abandoned => format!("{end}; {ABANDONED}"),
            _ => end,
        })
    }

    /// The message says only how the process ended
    /// ([`message_is_end`](Self::message_is_end)), or nothing: a renderer
    /// whose header says the status leaves it out. A driver's own diagnostic
    /// beside an exit (`go vet found 2 issues`, a cdylib's `--- FAIL`
    /// lines) is not, and is shown. Read from the typed flag, never by
    /// comparing the message with the status's words.
    pub fn message_is_status(&self) -> bool {
        self.message_is_end || self.diagnostic.message.is_empty()
    }

    /// The message a renderer whose header says how the process ended
    /// shows under it: [`message_without_end`](Self::message_without_end)
    /// when the engine said the end beside other words, else the whole
    /// message. Nothing is cut from the message's text.
    pub fn message_beside_status(&self) -> &str {
        self.message_without_end
            .as_deref()
            .unwrap_or(&self.diagnostic.message)
    }
}

/// What a box adds under a timeout whose run was abandoned, and what the
/// message of such a failure ends with.
pub const ABANDONED: &str = "abandoned: the run did not stop once cancelled and heph stopped \
                             waiting for it, so its process may still be running";

/// The name of a signal a process commonly dies of.
pub fn signal_name(sig: i32) -> Option<&'static str> {
    Some(match sig {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        _ => return None,
    })
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Where in a target's life a failure happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailedIn {
    /// Before the target's process ran, or with no process at all: a
    /// provider's source file, a spec, a parse, a link, a missing dep.
    #[default]
    BeforeRun,
    /// The process itself: it exited non-zero, was killed, or timed out.
    Exec,
    /// After the process ran: its outputs, the cache store, a `--frozen`
    /// check, the codegen write-back.
    AfterRun,
}

impl FailedIn {
    fn is_before_run(&self) -> bool {
        matches!(self, Self::BeforeRun)
    }

    /// The name [`FailedIn`] is written as.
    fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "before_run" => Self::BeforeRun,
            "exec" => Self::Exec,
            "after_run" => Self::AfterRun,
            _ => return None,
        })
    }

    /// Decoded as [`lenient_stage`](crate::diagnostic) decodes a stage: an
    /// unknown name (a newer host's) is [`AfterRun`](Self::AfterRun), which
    /// keeps the failure's box and its log row. Never [`Exec`](Self::Exec):
    /// under a streamed run that hides the box
    /// ([`FailureRecord::told_streamed`]), and nothing would say the failure.
    /// Only a value that is not a string fails the decode.
    fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Ok(Self::from_name(&name).unwrap_or(Self::AfterRun))
    }
}

/// How a failed process exited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitData {
    /// The code it exited with; `None` for a signal, or a status known only
    /// as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// The signal that killed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// The status as the driver spelled it (`exit status: 1`).
    #[serde(default)]
    pub status: String,
}

/// Where a failed run's log is: a reference, never the text (D7b).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRef {
    /// The failure slot's `log.txt`; `None` when no copy is kept on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The slot fill this record's log belongs to, so a reader can tell the
    /// log was since replaced by a newer failed run. Never hashed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_id: Option<String>,
    /// How many lines the log has; 0 when not counted.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub lines: u64,
    /// The scrubbed tail, for a target whose log may not be kept on disk (its
    /// outputs are credential material): within [`RECORD_CAP`], the end kept.
    ///
    /// In-process only, never serialized (E2): a record rides `ResultEnd`
    /// and `FileFailed` into `events.ndjson`, the session store and hook
    /// plugins, and a material run's tail must reach none of them. Nothing
    /// on disk needs it: a material run's claim writes no `diagnostic.json`.
    #[serde(skip)]
    pub memory_tail: Option<String>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// A `--frozen` check's diff: generated output (new) against the tree (old),
/// one [`DiffLine`] per line, each carrying what it is. Its text, line by
/// line, is a unified diff, one per differing file; a renderer styles a line
/// by its [`DiffOp`], never by its text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenDiff {
    /// The lines, in order.
    pub lines: Vec<DiffLine>,
    /// Lines after the last were cut to keep the record within its cap
    /// ([`bounded`](Self::bounded)).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One line of a [`FrozenDiff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    /// What the line is.
    pub op: DiffOp,
    /// The line as shown, its marker (`+`, `-`, ` `, `---`, `@@`) included,
    /// without a line terminator.
    pub text: String,
}

/// What a [`DiffLine`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffOp {
    /// A file's `---`/`+++` header or a hunk's `@@` range.
    Header,
    /// A line only the generated output has.
    Added,
    /// A line only the tree has.
    Removed,
    /// A line both have, around a change.
    Context,
    /// A remark about the file rather than one of its lines: a mode
    /// change, a missing final newline.
    Note,
}

impl DiffLine {
    pub fn new(op: DiffOp, text: impl Into<String>) -> Self {
        Self {
            op,
            text: text.into(),
        }
    }
}

impl FrozenDiff {
    pub fn push(&mut self, op: DiffOp, text: impl Into<String>) {
        self.lines.push(DiffLine::new(op, text));
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The bytes of text the diff holds, for [`FailureRecord::text_len`].
    pub fn text_len(&self) -> usize {
        self.lines.iter().map(|l| l.text.len()).sum()
    }

    /// The diff within a snippet's caps, as
    /// [`bound_snippet`](crate::diagnostic::bound_snippet) keeps one: at most
    /// [`SNIPPET_LINES_CAP`](crate::diagnostic::SNIPPET_LINES_CAP) lines,
    /// each cut by [`bound_line`](crate::diagnostic::bound_line). `cut` set
    /// when anything was cut.
    #[must_use]
    pub fn bounded(self, cut: &mut bool) -> Self {
        let mut truncated = self.truncated;
        if self.lines.len() > crate::diagnostic::SNIPPET_LINES_CAP {
            truncated = true;
            *cut = true;
        }
        let lines = self
            .lines
            .into_iter()
            .take(crate::diagnostic::SNIPPET_LINES_CAP)
            .map(|l| DiffLine {
                op: l.op,
                text: crate::diagnostic::bound_line(&l.text, cut),
            })
            .collect();
        Self { lines, truncated }
    }
}

impl FromIterator<DiffLine> for FrozenDiff {
    fn from_iter<I: IntoIterator<Item = DiffLine>>(iter: I) -> Self {
        Self {
            lines: iter.into_iter().collect(),
            truncated: false,
        }
    }
}

/// The unified diff's text: each line and its newline, then `…` on a line
/// of its own when lines were cut.
impl std::fmt::Display for FrozenDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for l in &self.lines {
            writeln!(f, "{}", l.text)?;
        }
        if self.truncated {
            writeln!(f, "…")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::{
        Hint, HintKind, SNIPPET_LINE_CAP, SNIPPET_LINES_CAP, SourceLoc, Stage,
    };

    /// A frozen diff within a snippet's caps keeps each line's op: the
    /// first lines kept, a long one cut by chars, the rest counted as cut.
    #[test]
    fn frozen_diff_bounded_keeps_ops() {
        let long = format!("+{}", "x".repeat(SNIPPET_LINE_CAP + 5));
        let diff: FrozenDiff = std::iter::once(DiffLine::new(DiffOp::Added, long))
            .chain((0..20).map(|i| DiffLine::new(DiffOp::Removed, format!("-{i}"))))
            .collect();
        let mut cut = false;
        let small = FrozenDiff::from_iter([DiffLine::new(DiffOp::Context, " a")]);
        assert_eq!(small.clone().bounded(&mut cut), small);
        assert!(!cut);
        let kept = diff.bounded(&mut cut);
        assert!(cut);
        assert!(kept.truncated);
        assert_eq!(kept.lines.len(), SNIPPET_LINES_CAP);
        let first = kept.lines.first().expect("first");
        assert_eq!(first.op, DiffOp::Added);
        assert_eq!(first.text.chars().count(), SNIPPET_LINE_CAP);
        assert!(kept.lines.iter().skip(1).all(|l| l.op == DiffOp::Removed));
        assert!(kept.to_string().ends_with("-8\n…\n"), "{kept}");
    }

    /// A sparse record (stage and message only) decodes, every absent fact
    /// at its default, and a full one survives a round trip unchanged. Absent
    /// facts are left off the wire.
    #[test]
    fn failure_record_serde_roundtrip_sparse() {
        let sparse: FailureRecord =
            serde_json::from_str(r#"{"diagnostic":{"stage":"run","message":"boom"}}"#)
                .expect("sparse decodes");
        assert_eq!(
            sparse,
            FailureRecord::new(Diagnostic::new(Stage::Run, "boom"))
        );
        assert_eq!(
            serde_json::to_string(&sparse).expect("encode"),
            r#"{"diagnostic":{"stage":"run","message":"boom"}}"#
        );

        let full = FailureRecord {
            addr: Some("//p:t".into()),
            entry: "//p:t".into(),
            causes: vec!["a".into()],
            more_causes: 3,
            path: vec!["//p:t".into()],
            failed_in: FailedIn::Exec,
            exit: Some(ExitData {
                code: None,
                signal: Some(9),
                status: "signal: 9".into(),
            }),
            timed_out: Some(TimedOutData {
                timeout_ms: 1000,
                abandoned: true,
            }),
            message_is_end: true,
            message_without_end: Some("its remedy".into()),
            frozen_diff: Some(FrozenDiff::from_iter([
                DiffLine::new(DiffOp::Removed, "-a"),
                DiffLine::new(DiffOp::Added, "+b"),
            ])),
            cancelled: true,
            surface_top: true,
            left_behind: Some(LeftBehindData {
                sandbox: Some("x (kept)".into()),
                kept: vec![crate::events::KeptGroup {
                    name: "report".into(),
                    dir: true,
                    files: 3,
                }],
                kept_more: 2,
                ..LeftBehindData::default()
            }),
            log: Some(LogRef {
                path: Some("/h/failures/k/log.txt".into()),
                fill_id: Some("f1".into()),
                lines: 12,
                memory_tail: None,
            }),
            streamed: true,
            took_down: Some(TookDownData {
                named: vec!["//p:up".into()],
                total: 4,
            }),
            ..FailureRecord::new(
                Diagnostic::new(Stage::Parse, "bad")
                    .with_location(SourceLoc::checked("p/BUILD".into(), 4, 5).expect("loc"))
                    .with_hint(Hint::new(HintKind::DidYouMean, "deps"))
                    .with_plugin("go"),
            )
        };
        let json = serde_json::to_string(&full).expect("encode");
        assert!(json.contains(r#""stage":"parse""#), "{json}");
        assert!(json.contains(r#""kind":"did_you_mean""#), "{json}");
        assert!(json.contains(r#""failed_in":"exec""#), "{json}");
        assert!(json.contains(r#""message_is_end":true"#), "{json}");
        assert!(
            json.contains(r#""message_without_end":"its remedy""#),
            "{json}"
        );
        let back: FailureRecord = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, full);
    }

    /// R6-7/R6-9: whether the message is the status, and what is shown
    /// beside the status, are read from the typed fields the engine set,
    /// never by comparing the message with the status's words.
    #[test]
    fn message_beside_status_reads_typed_fields() {
        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "exit status 1"));
        rec.exit = Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        });
        // Words that read as the status, with no flag: a driver's own.
        assert!(!rec.message_is_status());
        assert_eq!(rec.message_beside_status(), "exit status 1");
        rec.message_is_end = true;
        assert!(rec.message_is_status());

        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "fix it: exit status 1"));
        assert!(!rec.message_is_status());
        assert_eq!(rec.message_beside_status(), "fix it: exit status 1");
        rec.message_without_end = Some("fix it".into());
        assert_eq!(rec.message_beside_status(), "fix it");
        assert!(!rec.message_is_status());

        assert!(FailureRecord::new(Diagnostic::new(Stage::Run, "")).message_is_status());
    }

    /// U43: a streamed exec failure is told in its line, box left out,
    /// whatever came after the exit. What its line could not say (the
    /// fixes, a failure_out kept or not, a kept sandbox) is told in lines
    /// of its own; with
    /// nothing such, the line is all.
    #[test]
    fn told_streamed_with_lines_for_what_came_after_the_exit() {
        use crate::events::{FixesData, LeftBehindData};
        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "exit status 1"));
        rec.failed_in = FailedIn::Exec;
        rec.streamed = true;
        assert!(rec.told_streamed() && rec.told_in_full());
        rec.left_behind = Some(LeftBehindData::default());
        assert!(rec.told_in_full(), "nothing came after the exit");
        let written = |paths: Vec<String>| FixesData::Written {
            root: "/w".into(),
            paths,
            list: None,
            paths_more: 0,
        };
        rec.left_behind = Some(LeftBehindData {
            fixes: Some(written(Vec::new())),
            ..Default::default()
        });
        assert!(
            rec.told_in_full(),
            "fixes that matched the tree: nothing to say"
        );
        for left in [
            LeftBehindData {
                outputs_not_kept: vec!["create output tar".into(), "not a directory".into()],
                ..Default::default()
            },
            LeftBehindData {
                fixes: Some(FixesData::NotWritten {
                    reason: "an in_place source changed while the target ran".into(),
                    detail: Vec::new(),
                    cause: Some(crate::events::NotWrittenCause::MovedSource),
                }),
                ..Default::default()
            },
            LeftBehindData {
                fixes: Some(written(vec!["a.go".into()])),
                ..Default::default()
            },
            // RUN-20, RUN-25: what it kept is said after the line too.
            LeftBehindData {
                outputs: Some("/h/failures/t/out".into()),
                ..Default::default()
            },
            LeftBehindData {
                sandbox: Some("/h/sandbox/t (kept)".into()),
                ..Default::default()
            },
        ] {
            rec.left_behind = Some(left);
            assert!(rec.told_streamed(), "no box: {:?}", rec.left_behind);
            assert!(rec.told_after_exit(), "{:?}", rec.left_behind);
            assert!(!rec.told_in_full(), "{:?}", rec.left_behind);
        }
        // Not streamed: the box says it all, and no line is told.
        rec.streamed = false;
        assert!(!rec.told_streamed() && !rec.told_after_exit() && !rec.told_in_full());
    }

    /// The error text of what failed after the exit is text the record
    /// prints, so [`RECORD_CAP`] counts it; written paths are not.
    #[test]
    fn text_len_counts_what_failed_after_the_exit() {
        use crate::events::{FixesData, LeftBehindData};
        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "exit status 1"));
        let bare = rec.text_len();
        rec.left_behind = Some(LeftBehindData {
            outputs_not_kept: vec!["ab".into(), "cd".into()],
            fixes: Some(FixesData::NotWritten {
                reason: "ef".into(),
                detail: vec!["g".into(), "hi".into()],
                cause: None,
            }),
            ..Default::default()
        });
        assert_eq!(rec.text_len(), bare + 4 + 2 + 3);
        rec.left_behind = Some(LeftBehindData {
            fixes: Some(FixesData::Written {
                root: "/w".into(),
                paths: vec!["a.go".into()],
                list: None,
                paths_more: 0,
            }),
            ..Default::default()
        });
        assert_eq!(rec.text_len(), bare);
    }

    /// U44: lines after the exit come from typed facts only, never from
    /// the message's words. A streamed record whose message names what
    /// failed after the exit, with no typed fact beside it (a driver that
    /// wrote it into its error's text alone), is told in full by its line;
    /// the text is only in the record's message, which `--json` and `heph
    /// inspect failure` carry. A cdylib driver's facts cross typed since
    /// ABI 0.22.0 (`RunFailure` fields 8 and 9).
    #[test]
    fn a_streamed_record_without_typed_facts_is_told_in_full() {
        let mut rec = FailureRecord::new(Diagnostic::new(
            Stage::Run,
            "failure_out not kept: create output tar: Not a directory: exit status 1",
        ));
        rec.failed_in = FailedIn::Exec;
        rec.streamed = true;
        rec.left_behind = Some(crate::events::LeftBehindData::default());
        assert!(rec.told_in_full(), "{rec:?}");
        assert!(!rec.told_after_exit());
    }

    /// A newer host's `failed_in` decodes: an older CI-report plugin's event stream
    /// must not end on it (compat F1). It reads as after the run, which
    /// keeps the box and its log row: never `exec`, which under a streamed
    /// run would hide the box (`told_streamed`). Absent is before the run.
    #[test]
    fn failed_in_unknown_decodes_as_after_run() {
        let rec: FailureRecord = serde_json::from_str(
            r#"{"diagnostic":{"stage":"run","message":"boom"},"failed_in":"in_orbit","streamed":true}"#,
        )
        .expect("an unknown failed_in decodes");
        assert_eq!(rec.failed_in, FailedIn::AfterRun);
        assert!(!rec.told_streamed());
        for (name, want) in [
            ("before_run", FailedIn::BeforeRun),
            ("exec", FailedIn::Exec),
            ("after_run", FailedIn::AfterRun),
        ] {
            let json =
                format!(r#"{{"diagnostic":{{"stage":"run","message":"m"}},"failed_in":"{name}"}}"#);
            let rec: FailureRecord = serde_json::from_str(&json).expect("decode");
            assert_eq!(rec.failed_in, want, "{name}");
        }
        let absent: FailureRecord =
            serde_json::from_str(r#"{"diagnostic":{"stage":"run","message":"m"}}"#)
                .expect("decode");
        assert_eq!(absent.failed_in, FailedIn::BeforeRun);
        let bad = serde_json::from_str::<FailureRecord>(
            r#"{"diagnostic":{"stage":"run","message":"m"},"failed_in":3}"#,
        );
        assert!(bad.is_err(), "only a value that is not a string fails");
    }

    /// The typed facts are additive: absent, a record decodes without them
    /// and encodes without the keys; a newer host's boundary name decodes as
    /// it is.
    #[test]
    fn boundary_and_missing_dep_are_optional() {
        let rec = FailureRecord::new(Diagnostic::new(crate::diagnostic::Stage::Link, "m"));
        let json = serde_json::to_string(&rec).expect("encode");
        assert!(
            !json.contains("boundary") && !json.contains("missing_dep"),
            "{json}"
        );
        let back: FailureRecord = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, rec);
        let newer = json.replacen('{', r#"{"boundary":"from_the_future","missing_dep":{"dep":"//d:m","declarer":"//c:y","origin_id":"deps"},"#, 1);
        let back: FailureRecord = serde_json::from_str(&newer).expect("decode");
        assert_eq!(back.boundary.as_deref(), Some("from_the_future"));
        assert_eq!(
            back.missing_dep.map(|m| m.declarer).as_deref(),
            Some("//c:y")
        );
    }

    /// A credential-material run's in-memory tail never rides the wire: the
    /// record on `ResultEnd`/`FileFailed` reaches `events.ndjson`, the
    /// session store and hook plugins (E2, D7b). A wire copy that names one
    /// decodes without it. In-process renderers read it off the record.
    #[test]
    fn memory_tail_never_serialized() {
        let rec = FailureRecord {
            log: Some(LogRef {
                memory_tail: Some("MATERIAL-TAIL".into()),
                ..LogRef::default()
            }),
            ..FailureRecord::new(Diagnostic::new(Stage::Run, "boom"))
        };
        let json = serde_json::to_string(&rec).expect("encode");
        assert!(!json.contains("MATERIAL-TAIL"), "{json}");
        assert!(!json.contains("memory_tail"), "{json}");
        let back: LogRef =
            serde_json::from_str(r#"{"lines":1,"memory_tail":"MATERIAL-TAIL"}"#).expect("decode");
        assert_eq!(back.memory_tail, None);
        assert_eq!(back.lines, 1);
    }

    /// A newer peer's hint kind is `Other`. A location that climbs out of the
    /// workspace is refused at decode, as at the plugin seam, but only the
    /// location goes: the diagnostic around it is kept. So does one of the
    /// wrong shape.
    #[test]
    fn decode_is_lenient_on_hint_kind_and_strict_on_location() {
        let d: Diagnostic = serde_json::from_str(
            r#"{"stage":"eval","message":"m","hints":[{"kind":"from_the_future","text":"t"}]}"#,
        )
        .expect("decodes");
        assert_eq!(d.hints, [Hint::new(HintKind::Other, "t")]);
        for loc in [
            r#"{"file":"../x","line":1,"col":1}"#,
            r#"{"file":"/etc/passwd","line":1,"col":1}"#,
            r#"{"file":"a","line":"one","col":1}"#,
            r#""p/BUILD:1:1""#,
            "null",
        ] {
            let rec: FailureRecord = serde_json::from_str(&format!(
                r#"{{"diagnostic":{{"stage":"eval","message":"m","location":{loc}}},"entry":"//p:t"}}"#
            ))
            .unwrap_or_else(|e| panic!("{loc}: the record decodes: {e}"));
            assert_eq!(rec.diagnostic.location, None, "{loc}");
            assert_eq!(
                (rec.diagnostic.message.as_str(), rec.entry.as_str()),
                ("m", "//p:t")
            );
        }
        // A sound one is kept.
        let d: Diagnostic = serde_json::from_str(
            r#"{"stage":"eval","message":"m","location":{"file":"p/BUILD","line":2,"col":3}}"#,
        )
        .expect("decodes");
        assert_eq!(
            d.location,
            Some(SourceLoc::checked("p/BUILD".into(), 2, 3).expect("loc"))
        );
    }

    /// A stage this heph does not know (a newer heph's slot, a newer
    /// plugin's record) decodes as `run`, the rest of the record intact; a
    /// stage that is not a string still fails.
    #[test]
    fn unknown_stage_decodes() {
        let rec: FailureRecord = serde_json::from_str(
            r#"{"diagnostic":{"stage":"from_the_future","message":"boom"},"exit":{"code":3}}"#,
        )
        .expect("an unknown stage decodes");
        assert_eq!(rec.diagnostic.stage, Stage::Run);
        assert_eq!(rec.diagnostic.message, "boom");
        assert_eq!(rec.exit.and_then(|x| x.code), Some(3));
        assert!(
            serde_json::from_str::<Diagnostic>(r#"{"stage":7,"message":"m"}"#).is_err(),
            "not a stage name"
        );
    }

    /// How a process ended, in the one wording every renderer shares: a
    /// timeout wins over the exit it caused, a signal is named when it is a
    /// common one, a status known only as text is said as the driver spelled
    /// it, and a failure with no process says nothing.
    #[test]
    fn process_end_words_each_way_a_process_ends() {
        let exit = |code, signal, status: &str| {
            let mut r = FailureRecord::new(Diagnostic::new(Stage::Run, "m"));
            r.exit = Some(ExitData {
                code,
                signal,
                status: status.into(),
            });
            r
        };
        let end = |r: &FailureRecord| r.process_end();
        assert_eq!(
            end(&exit(Some(3), None, "exit status: 3")).as_deref(),
            Some("exit status 3")
        );
        assert_eq!(
            end(&exit(None, Some(9), "signal: 9")).as_deref(),
            Some("killed by signal 9 (SIGKILL)")
        );
        assert_eq!(
            end(&exit(None, Some(64), "signal: 64")).as_deref(),
            Some("killed by signal 64")
        );
        assert_eq!(
            end(&exit(None, None, " remote: lost \n")).as_deref(),
            Some("remote: lost")
        );
        let mut timed = exit(None, Some(9), "signal: 9");
        timed.timed_out = Some(TimedOutData {
            timeout_ms: 90_000,
            abandoned: false,
        });
        assert_eq!(
            end(&timed).as_deref(),
            Some("timed out after 1m30s (its timeout)")
        );
        assert_eq!(
            end(&FailureRecord::new(Diagnostic::new(Stage::Run, "m"))),
            None
        );
    }
}
