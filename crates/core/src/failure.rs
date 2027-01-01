//! The compact record of one failure. Every renderer, `--json` and the failure
//! slot read it instead of the error chain that it was made from.
//!
//! The engine builds it once, when it records a culprit, always through
//! `engine::failure_record::compact`. That function removes secrets from every
//! text, and only then cuts the text to the caps here. The record is small: it
//! has no log text (a [`LogRef`] says where the log is) and no error chain. Each
//! text is within its cap, and the whole record is within [`RECORD_CAP`].
//!
//! It is in `hcore` because events carry it (`ResultEnd`, which also carries
//! [`LeftBehindData`]), and because `crates/tui` renders it without a
//! dependency on the engine.
//!
//! **Never hashed**: no type here implements `Hash`, so nothing about a
//! failure reaches a def hash, `hashin` or a cache key. The `compile_fail`
//! doctest `failure_record_has_no_hash` in `hplugin::diagnostic` checks this.
//! It is not here because this package is named `core`, and a doctest cannot
//! name it.

use crate::diagnostic::Diagnostic;
use crate::events::{CredentialRefreshData, LeftBehindData, TimedOutData};
use serde::{Deserialize, Serialize};

/// The most bytes one cause ([`FailureRecord::causes`]) keeps.
pub const CAUSE_CAP: usize = 512;
/// The most causes a record keeps, in input order. The rest are counted in
/// [`FailureRecord::more_causes`].
pub const CAUSES_CAP: usize = 16;
/// The most bytes of text a whole record holds ([`FailureRecord::text_len`]).
/// When a record is larger with each field within its own cap, causes are
/// dropped from the end, then the snippet, until it fits. Also the cap on
/// [`LogRef::memory_tail`].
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
    /// The address the failure was reached through. It is the culprit itself,
    /// or for a file culprit, the address whose lookup evaluated the file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub entry: String,
    /// What is wrong, at which stage, where and what to do. It is the
    /// failure's own diagnostic when it raised one, else one made from its
    /// cause.
    pub diagnostic: Diagnostic,
    /// The diagnostic's location names the culprit file itself
    /// ([`file`](Self::file)). False for a target culprit.
    ///
    /// The code that makes the record sets this from the two paths as the
    /// engine resolved them, before either is scrubbed or capped. A reader
    /// must not compare their texts. A renderer whose header names the file
    /// leaves out the `at <file>` row for a location with no line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub location_is_culprit_file: bool,
    /// The causes under the message. For an aggregate failure, they are its
    /// members, one line each. Otherwise they are the error frames under the
    /// failure's own diagnostic, outermost first, each with its own text (for
    /// a plugin's failed call to the host, the host's text). Holds the first
    /// [`CAUSES_CAP`] in order, each within [`CAUSE_CAP`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub causes: Vec<String>,
    /// How many causes were left out (`+N more`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_causes: u32,
    /// The shortest path from a requested target to the culprit, inclusive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    /// Where in the target's life it failed. A name from a newer heph still
    /// decodes ([`FailedIn::lenient`]). Otherwise a session reader would skip
    /// the whole event as a line that it cannot decode.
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
    /// The message says how the process ended and nothing else. This is so
    /// when the driver raised no diagnostic and no other error frame has text:
    /// the message is then [`process_end_message`](Self::process_end_message).
    ///
    /// The code that makes the message sets this. A reader must not work it
    /// out from the text. A renderer whose header says the end leaves the
    /// message out ([`message_is_status`](Self::message_is_status)).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_is_end: bool,
    /// The message without the process end, when the message holds the end
    /// and the text of other error frames, such as a driver's remedy or a
    /// refused write-back. It holds the whole text of each such frame, joined
    /// as in the message. A renderer whose header says the end shows this
    /// instead of the message.
    ///
    /// `None` when the message does not say the end, or says only the end
    /// ([`message_is_end`](Self::message_is_end)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_without_end: Option<String>,
    /// A `--frozen` check's diff (generated output against the tree), as
    /// typed lines, capped like a snippet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_diff: Option<FrozenDiff>,
    /// The run was stopped and did not fail: the error chain holds a
    /// cancellation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// Another request recorded this failure and returned it as its own result
    /// (`surface_top`). The facts here are copied from that record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub surface_top: bool,
    /// What the failed run left behind: the log path in the failure slot, what
    /// happened to the sandbox, `out/`, the `in_place` write-back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_behind: Option<LeftBehindData>,
    /// Where the run's log is. It holds no log text except
    /// [`LogRef::memory_tail`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogRef>,
    /// The run's output reached a terminal while it ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streamed: bool,
    /// The targets that failed only because this one did. They are known only
    /// when the request ends, so the event that reports the failure does not
    /// have them. The request fills them in when it returns its failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_down: Option<TookDownData>,
    /// The innermost engine boundary that the failure crossed, if any:
    /// `get_spec`, `get_def`, `link`, `meta`, `execute`, `run`, or one inside a
    /// run: `resolve_scratch`, `acquire_scratch`, `resolve_deferred`,
    /// `resolve_credentials`, `credentials`, `admit`. It sets the stage of a
    /// failure that raised no diagnostic. It is text and not an enum, so that
    /// a boundary from a newer heph still decodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<String>,
    /// Set when a target depends on one that does not exist: who declared the
    /// dependency, and on what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_dep: Option<MissingDepData>,
    /// Set when a family was requested without a value for each of its
    /// required params: which ones, and where its values come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_unbound: Option<FamilyUnboundData>,
    /// Set when no source of a needed credential applies here. It holds the
    /// credential and one step per source of its chain, as `heph auth explain`
    /// reports them. Each step's hint is also one of the diagnostic's hints,
    /// of kind
    /// [`CredentialSource`](crate::diagnostic::HintKind::CredentialSource).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_walk: Option<CredentialWalkData>,
    /// Set when the run was refused before its command started, because the
    /// run's process cannot reach an endpoint on this host that presents a
    /// credential. The runner said that it has no route there. The message
    /// names them too, and ends with the presenter's remedy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_unreachable: Option<ClientUnreachableData>,
    /// What the failed run got of the CAs added to this machine. The driver decides
    /// what it does with them. `None` if the target did not get to run, or if the
    /// engine has no config for the CAs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkData>,
    /// Set when the target needs a feature that its plugin or this heph lacks:
    /// which plugin, and which feature. The message says who lacks it and what
    /// to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_feature_absent: Option<PluginFeatureAbsentData>,
    /// What the timer that refreshes credentials early did before the run
    /// failed: the last [`REFRESH_EVENTS_CAP`] of its `credential_refresh`
    /// events, oldest first. Empty for a run that started no timer. It never
    /// holds credential material.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_refresh: Vec<CredentialRefreshData>,
}

/// The most `credential_refresh` events a record keeps
/// ([`FailureRecord::credential_refresh`]). Past the cap, it keeps the latest.
/// Their text counts toward [`RECORD_CAP`] too. A record over that cap drops
/// them before anything else, oldest first.
pub const REFRESH_EVENTS_CAP: usize = 32;

/// The bytes of text that one `credential_refresh` event holds, as
/// [`FailureRecord::text_len`] counts them: its names, its files, and the
/// sign-in command and remedy of a failure. Enum names and numbers do not
/// count.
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

/// The most sources a [`CredentialWalkData`] keeps, in chain order. The rest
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
    /// [`ClientUnreachableData::HELPER_SOCKET`]. It is text, so that a kind
    /// from a newer heph still decodes.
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
    /// heph's helper socket, which the run's process calls through `heph`.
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

/// What a command got of the CAs added to this machine
/// ([`FailureRecord::network`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkData {
    /// One of the constants of [`NetworkData`]. This is text, so that a state from
    /// a newer heph still decodes.
    pub state: String,
}

impl NetworkData {
    /// The run got a file with the public and the added CAs.
    pub const APPLIED: &'static str = "applied";
    /// The machine has only the public CAs.
    pub const NOTHING_TO_ADD: &'static str = "nothing_to_add";
    /// The user turned this off.
    pub const OFF: &'static str = "off";
    /// The runner did not say which network it is on, or heph could not find out.
    pub const RUNNER_UNANSWERED: &'static str = "runner_unanswered";
    /// heph could not find the CAs, or could not write them to a file.
    pub const DISCOVERY_FAILED: &'static str = "discovery_failed";

    pub fn new(state: &str) -> Self {
        Self {
            state: state.to_owned(),
        }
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
    /// The reason's code, such as `plugin_lacks_feature`. A newer heph can add
    /// others.
    pub reason: String,
    /// The side to upgrade, `heph` or `plugin`, if an upgrade helps.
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
/// here, why not and what to do about it. It holds only facts that the probe
/// states, such as the name of an environment variable, a path or a program. It
/// never holds the value of a credential.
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
    // There is no origin ID here. The origin ID of an input is internal to the
    // engine, and no reader may see it. The record's message names the option.
}

/// The targets that failed because of one culprit: the first few by name, in
/// the order they failed, and how many in all.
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
            network: None,
            plugin_feature_absent: None,
            credential_refresh: Vec::new(),
        }
    }

    /// The terminal already showed this failure. The process failed while its
    /// output streamed there, and the code that gave it the terminal printed
    /// one line right after that output:
    /// `✗ //t · exit status 1 · heph log //t`. So every renderer leaves the box
    /// out, but `--json` still has the failure. A failure after a streamed run
    /// (its outputs, the cache store) gets its box, without the log.
    ///
    /// That line is printed before heph does the work that follows the exit:
    /// an `in_place` write-back on failure, keeping the `failure_out` matches,
    /// keeping the sandbox. Renderers print the results of that work in
    /// separate lines, never in a box: see [`Self::told_after_exit`].
    pub fn told_streamed(&self) -> bool {
        self.streamed && self.failed_in == FailedIn::Exec && !self.cancelled
    }

    /// A [`told_streamed`](Self::told_streamed) failure that needs more lines
    /// after its streamed line. It does when heph kept `failure_out` matches or
    /// could not keep them, when the `in_place` write-back wrote fixes or says
    /// why it wrote none, or when there is something to say about the sandbox,
    /// for example that it was kept. Each fact comes from its typed field.
    /// False for any other failure.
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

    /// The streamed line said everything, so renderers print nothing more:
    /// [`told_streamed`](Self::told_streamed) and not
    /// [`told_after_exit`](Self::told_after_exit).
    pub fn told_in_full(&self) -> bool {
        self.told_streamed() && !self.told_after_exit()
    }

    /// The bytes of text the record holds, as [`RECORD_CAP`] counts them. This
    /// is every text that it would print about the failure, with the error
    /// text of what failed after the exit.
    ///
    /// These do not count:
    /// - the path, which is as deep as the graph and is limited where the
    ///   request keeps it;
    /// - the paths of files left on disk;
    /// - the log, whose tail in memory has its own cap.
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
            + self.network.as_ref().map_or(0, |n| n.state.len())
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

    /// How the failed process ended: its timeout (`timed out after 1s (its
    /// timeout)`), its exit (`exit status 3`) or its signal (`killed by signal
    /// 9 (SIGKILL)`). `None` when the failure is not a process that ended.
    ///
    /// The header of a box, the streamed line, and the message of a process
    /// failure whose driver raised no diagnostic all use this text, so that
    /// they always agree.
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

    /// The message for a process failure whose driver raised no diagnostic. It
    /// is [`process_end`](Self::process_end), followed by [`ABANDONED`] when
    /// the run timed out and was abandoned. `None` when the failure is not a
    /// process that ended.
    pub fn process_end_message(&self) -> Option<String> {
        let end = self.process_end()?;
        Some(match &self.timed_out {
            Some(t) if t.abandoned => format!("{end}; {ABANDONED}"),
            _ => end,
        })
    }

    /// The message says only how the process ended
    /// ([`message_is_end`](Self::message_is_end)), or is empty. A renderer
    /// whose header says the status leaves such a message out. False for a
    /// driver's own diagnostic about a process that exited (`go vet found 2
    /// issues`, `--- FAIL` lines), which is shown. This reads the typed flag
    /// and never compares the message with the text of the status.
    pub fn message_is_status(&self) -> bool {
        self.message_is_end || self.diagnostic.message.is_empty()
    }

    /// The message to show under a header that says how the process ended. It
    /// is [`message_without_end`](Self::message_without_end) when that is set,
    /// else the whole message. This cuts nothing from the message's text.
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

/// The name of a signal that commonly kills a process.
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

    /// Decodes an unknown name, from a newer heph, as
    /// [`AfterRun`](Self::AfterRun), which keeps the failure's box and its log
    /// row. It must not be [`Exec`](Self::Exec): in a streamed run that hides
    /// the box ([`FailureRecord::told_streamed`]), and nothing would show the
    /// failure. Only a value that is not a string fails to decode.
    /// `lenient_stage` in [`crate::diagnostic`] does the same for a stage.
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

/// Where a failed run's log is. It is a reference and does not hold the text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRef {
    /// The failure slot's `log.txt`; `None` when no copy is kept on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The ID of the run that wrote this log to the slot. With it, a reader can
    /// tell that a newer failed run has replaced the log. Never hashed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_id: Option<String>,
    /// How many lines the log has; 0 when not counted.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub lines: u64,
    /// The end of the log, scrubbed and within [`RECORD_CAP`], for a target
    /// whose log may not be kept on disk because its outputs are credential
    /// material.
    ///
    /// It stays in this process and is never serialized. `ResultEnd` and
    /// `FileFailed` carry a record into `events.ndjson`, the session store and
    /// hook plugins, and none of them may get the log of such a run. Nothing
    /// on disk needs it, because such a run writes no `diagnostic.json`.
    #[serde(skip)]
    pub memory_tail: Option<String>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// The diff of a `--frozen` check: generated output (new) against the tree
/// (old), one [`DiffLine`] per line. The text of the lines is a unified diff,
/// one per file that differs. A renderer styles a line by its [`DiffOp`], never
/// by its text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenDiff {
    /// The lines, in order.
    pub lines: Vec<DiffLine>,
    /// Lines after the last one here were cut, to keep the record within its
    /// cap ([`bounded`](Self::bounded)).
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
    /// each cut by [`bound_line`](crate::diagnostic::bound_line). Sets `cut`
    /// when it cuts anything.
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

    /// Cutting a frozen diff to the caps of a snippet keeps the first lines,
    /// each with its op. A long line is cut by chars, and the diff is marked
    /// as truncated.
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

    /// A record with only a stage and a message decodes, with every absent
    /// fact at its default. A full one survives a round trip unchanged. An
    /// absent fact is not serialized.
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

    /// Whether the message is the status, and what is shown beside the
    /// status, come from the typed fields that the engine set. The message is
    /// never compared with the text of the status.
    #[test]
    fn message_beside_status_reads_typed_fields() {
        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "exit status 1"));
        rec.exit = Some(ExitData {
            code: Some(1),
            signal: None,
            status: "exit status: 1".into(),
        });
        // The text equals the status, but the flag is not set, so it is a
        // driver's own message.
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

    /// A streamed process failure gets its one line and no box, whatever came
    /// after the exit. What that line could not say (the fixes, a
    /// `failure_out` kept or not, a kept sandbox) gets separate lines. When
    /// there is nothing of that kind, nothing more is printed.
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
            // What the run kept is also printed after the line.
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
        // Not streamed: the box says everything, and there is no line.
        rec.streamed = false;
        assert!(!rec.told_streamed() && !rec.told_after_exit() && !rec.told_in_full());
    }

    /// The error text of what failed after the exit is text the record
    /// prints, so [`RECORD_CAP`] counts it. The paths of written files do not
    /// count.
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

    /// The lines after the exit come only from typed facts, never from the text
    /// of the message. A driver can put what failed after the exit only in the
    /// text of its error, with no typed fact. For such a streamed record,
    /// nothing is printed after its line, and the text is only in the message
    /// that `--json` and `heph inspect failure` show.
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

    /// A `failed_in` from a newer heph decodes. Without this, a session reader
    /// would skip the whole event. It reads as after the run, which keeps the
    /// box and its log row. As `exec`, it would hide the box of a streamed run
    /// (`told_streamed`). When absent, it reads as before the run.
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

    /// A record from before `network` still loads, and so does one with a state
    /// from a newer heph.
    #[test]
    fn network_loads_from_an_older_and_a_newer_heph() {
        let load = |network: &str| {
            let json = format!(r#"{{"diagnostic":{{"stage":"run","message":"m"}}{network}}}"#);
            let rec: FailureRecord = serde_json::from_str(&json).expect("decode");
            rec.network
        };
        assert_eq!(load(""), None);
        assert_eq!(
            load(r#","network":{"state":"from_the_future"}"#),
            Some(NetworkData::new("from_the_future"))
        );
    }

    /// A record without the typed facts decodes, and encodes without their
    /// keys. The name of a boundary from a newer heph is kept as it is.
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

    /// The log tail of a run whose outputs are credential material is never
    /// serialized, because the record in `ResultEnd` and `FileFailed` reaches
    /// `events.ndjson`, the session store and hook plugins. A serialized
    /// record that has a tail decodes without it. Only renderers in this
    /// process read it.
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

    /// A hint kind from a newer heph decodes as `Other`. A location outside the
    /// workspace, or one of the wrong shape, is dropped, and the diagnostic
    /// around it is kept.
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

    /// A stage that this heph does not know, for example in the slot of a newer
    /// heph, decodes as `run`. The rest of the record stays the same. A stage
    /// that is not a string still fails.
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

    /// A timeout wins over the exit that it caused. A common signal is named. A
    /// status known only as text is shown as the driver wrote it. A failure
    /// with no process has no end.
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
