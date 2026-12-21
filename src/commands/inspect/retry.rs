//! `heph inspect retry`: a target's effective retry policy, each field with
//! the declaration it came from (engine-retry D13, I4).
//!
//! The answer is [`RetryPolicy::resolve`], the same function the engine runs
//! when an attempt fails retryably, over the same two declarations: the
//! target's own (`EngineTargetSpec::retry`, which the engine takes off the
//! spec before any driver parses it, I1) and its driver's advertised default
//! (`TargetDef::retry`). Nothing is built: resolving the def may run provider
//! targets, as `inspect def` does, but never the target.

use crate::tui::session::SessionSlot;
use std::sync::Arc;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;
use hplugin::retry::{PolicyState, RetryPolicy, RetrySource, Sourced};
use serde::Serialize;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::Engine;
use crate::engine::request_state::RequestState;
use crate::htaddr::Addr;
use crate::tui::LogSink;

/// The note for a policy that is on over a driver that advertises no
/// default: by the drivers' convention (docs/RETRY.md), no failure of this
/// target will ever be marked retryable, so the policy never applies.
pub const MARKS_NOTHING: &str = "enabled, but this driver marks nothing retryable";

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<RetryPolicyView>,
}

/// `heph inspect retry --json`: a target's effective retry policy.
#[derive(Debug, Clone, PartialEq, Serialize, output::Record)]
pub struct RetryPolicyView {
    /// The target's address.
    pub addr: String,
    /// Whether a retryable failure is run again: `enabled`, `disabled` (a
    /// declaration turned it off) or `no_policy` (neither the target nor its
    /// driver declares one). A name, not a closed set.
    pub state: String,
    /// Whether retrying is on, and which declaration says so.
    pub enabled: SourcedBool,
    /// The retries allowed after the first attempt, and where that comes
    /// from. Counts even when the policy is off.
    pub max_retries: SourcedInteger,
    /// "Attempt n of M"'s `M`: the first attempt and every retry the policy
    /// allows; 1 when it is off.
    pub max_attempts: u64,
    /// The waits between attempts, each field with its source.
    pub backoff: BackoffView,
    /// The registry name of the target's driver.
    pub driver: String,
    /// Whether the driver advertises a default policy for this target. A
    /// driver that may mark a failure retryable advertises one for exactly
    /// the targets it may mark, so `false` means none of its failures is
    /// ever retried.
    pub driver_default: bool,
    /// A remark on the policy, for a person: set when it is enabled over a
    /// driver that advertises no default. Its wording is not contract; a
    /// program keys on `state` and `driver_default`.
    pub note: Option<String>,
}

/// The policy's backoff, as resolved.
#[derive(Debug, Clone, PartialEq, Serialize, output::Shape)]
pub struct BackoffView {
    /// The wait before the first retry, in milliseconds.
    pub initial_ms: SourcedInteger,
    /// The longest any wait may be, in milliseconds.
    pub max_ms: SourcedInteger,
    /// What each wait is multiplied by.
    pub multiplier: SourcedNumber,
}

/// A resolved boolean and the declaration it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
pub struct SourcedBool {
    pub value: bool,
    pub source: PolicySource,
}

/// A resolved whole number and the declaration it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
pub struct SourcedInteger {
    pub value: u64,
    pub source: PolicySource,
}

/// A resolved number and the declaration it came from.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, output::Shape)]
pub struct SourcedNumber {
    pub value: f64,
    pub source: PolicySource,
}

/// Where a resolved field came from: the target's own `retry`, its driver's
/// advertised default, or the engine's default. Serialized as `target`,
/// `driver` or `engine`: a name, not a closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum PolicySource {
    Target,
    Driver,
    Engine,
}

impl From<RetrySource> for PolicySource {
    fn from(s: RetrySource) -> Self {
        match s {
            RetrySource::Target => Self::Target,
            RetrySource::Driver => Self::Driver,
            RetrySource::Engine => Self::Engine,
        }
    }
}

impl PolicySource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Driver => "driver",
            Self::Engine => "engine",
        }
    }
}

/// Whole milliseconds, as declared (`RetryBackoff` holds whole `u64`
/// milliseconds, so the conversion back never saturates).
fn millis(s: Sourced<std::time::Duration>) -> SourcedInteger {
    SourcedInteger {
        value: u64::try_from(s.value.as_millis()).unwrap_or(u64::MAX),
        source: s.source.into(),
    }
}

impl RetryPolicyView {
    /// The view of `policy` for `addr`, whose driver `driver` advertises a
    /// default when `driver_default`.
    pub fn new(addr: &Addr, driver: &str, policy: &RetryPolicy, driver_default: bool) -> Self {
        let state = policy.state();
        let note = (state == PolicyState::Enabled && !driver_default).then(|| MARKS_NOTHING.into());
        Self {
            addr: addr.format(),
            state: match state {
                PolicyState::Enabled => "enabled",
                PolicyState::Disabled => "disabled",
                PolicyState::NoPolicy => "no_policy",
            }
            .to_string(),
            enabled: SourcedBool {
                value: policy.enabled.value,
                source: policy.enabled.source.into(),
            },
            max_retries: SourcedInteger {
                value: u64::from(policy.max_retries.value),
                source: policy.max_retries.source.into(),
            },
            max_attempts: u64::from(policy.max_attempts()),
            backoff: BackoffView {
                initial_ms: millis(policy.initial),
                max_ms: millis(policy.max),
                multiplier: SourcedNumber {
                    value: policy.multiplier.value,
                    source: policy.multiplier.source.into(),
                },
            },
            driver: driver.to_string(),
            driver_default,
            note,
        }
    }

    /// The text form: a summary line, one line per field with its source,
    /// then the note.
    pub fn write_text(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        let fmt_ms = |ms: u64| hcore::units::format_duration(std::time::Duration::from_millis(ms));
        let summary = match self.state.as_str() {
            "enabled" => format!("retry enabled, up to {} attempts", self.max_attempts),
            "disabled" => "retry disabled".to_string(),
            _ => "no retry policy; set `retry = True` to enable".to_string(),
        };
        writeln!(w, "{}  {summary}", self.addr)?;
        let rows = [
            (
                "enabled",
                self.enabled.value.to_string(),
                self.enabled.source,
            ),
            (
                "max_retries",
                self.max_retries.value.to_string(),
                self.max_retries.source,
            ),
            (
                "backoff.initial",
                fmt_ms(self.backoff.initial_ms.value),
                self.backoff.initial_ms.source,
            ),
            (
                "backoff.max",
                fmt_ms(self.backoff.max_ms.value),
                self.backoff.max_ms.source,
            ),
            (
                "backoff.multiplier",
                self.backoff.multiplier.value.to_string(),
                self.backoff.multiplier.source,
            ),
        ];
        for (name, value, source) in rows {
            writeln!(w, "  {name:<19} {value:<8} ({})", source.as_str())?;
        }
        if let Some(note) = &self.note {
            writeln!(w, "note: {note}")?;
        }
        Ok(())
    }
}

/// `addr`'s effective retry policy, resolved from its spec and its def.
pub async fn policy_view(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
) -> anyhow::Result<RetryPolicyView> {
    let spec = Arc::clone(engine)
        .get_spec(Arc::clone(rs), addr)
        .await
        .with_context(|| format!("resolving the spec of {}", addr.format()))?;
    let def = Arc::clone(engine)
        .get_def(Arc::clone(rs), addr)
        .await
        .with_context(|| format!("resolving the def of {}", addr.format()))?;
    let advertised = def.target_def.retry.as_deref();
    let policy = RetryPolicy::resolve(spec.retry.as_ref(), advertised);
    Ok(RetryPolicyView::new(
        addr,
        &def.driver,
        &policy,
        advertised.is_some(),
    ))
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let addr = parse_addr_arg(&args.addr)?;
    let json = args.out.clone();
    run_engine_command_out(
        format!("Retry {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    crate::tui::paused!(ctx, { json.null(&cancelled) })?;
                }
                return Err(missing);
            }
            // Resolving the def may run provider targets, recording rich
            // failures in `rs`; `finalize` prefers those over the returned
            // error and prints on success.
            let res = policy_view(&engine, &rs, &addr).await;
            crate::commands::errors::finalize(&ctx, &rs, res, None, |view| {
                if json.enabled() {
                    return json.record(&view, &cancelled);
                }
                view.write_text(&mut std::io::stdout().lock())
                    .context("printing the retry policy")
            })
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::provider::{RetryBackoff, RetrySpec};

    fn addr() -> Addr {
        crate::htaddr::parse_addr("//p:t").expect("addr")
    }

    #[test]
    fn record_keys_subset_of_fields() {
        let p = RetryPolicy::resolve(Some(&RetrySpec::on()), None);
        output::check_keys(&RetryPolicyView::new(&addr(), "bash", &p, false)).expect("keys");
    }

    /// The note is the one case it exists for: on, over a driver that
    /// advertises nothing. Off, no policy, or a driver default: none.
    #[test]
    fn the_note_marks_an_enabled_policy_no_failure_reaches() {
        let on = RetrySpec::on();
        let view = |target: Option<&RetrySpec>, driver: Option<&RetrySpec>| {
            RetryPolicyView::new(
                &addr(),
                "d",
                &RetryPolicy::resolve(target, driver),
                driver.is_some(),
            )
        };
        assert_eq!(view(Some(&on), None).note.as_deref(), Some(MARKS_NOTHING));
        assert_eq!(view(Some(&on), Some(&on)).note, None);
        assert_eq!(view(None, Some(&on)).note, None);
        assert_eq!(view(None, None).note, None);
        assert_eq!(view(None, None).state, "no_policy");
        assert_eq!(view(Some(&RetrySpec::off()), None).note, None);
        assert_eq!(view(Some(&RetrySpec::off()), None).state, "disabled");
    }

    /// The text form names every field's source and the note.
    #[test]
    fn text_names_each_source() {
        let target = RetrySpec {
            enabled: None,
            max_retries: Some(2),
            backoff: RetryBackoff {
                initial_ms: Some(500),
                ..RetryBackoff::default()
            },
        };
        let p = RetryPolicy::resolve(Some(&target), None);
        let mut out = Vec::new();
        RetryPolicyView::new(&addr(), "bash", &p, false)
            .write_text(&mut out)
            .expect("write");
        let text = String::from_utf8(out).expect("utf-8");
        assert_eq!(
            text,
            "//p:t  retry enabled, up to 3 attempts\n\
             \x20 enabled             true     (target)\n\
             \x20 max_retries         2        (target)\n\
             \x20 backoff.initial     500ms    (target)\n\
             \x20 backoff.max         30s      (engine)\n\
             \x20 backoff.multiplier  2        (engine)\n\
             note: enabled, but this driver marks nothing retryable\n"
        );
    }

    /// With no policy anywhere, the summary says how to turn one on.
    #[test]
    fn text_without_a_policy_says_how_to_enable_it() {
        let mut out = Vec::new();
        RetryPolicyView::new(&addr(), "bash", &RetryPolicy::resolve(None, None), false)
            .write_text(&mut out)
            .expect("write");
        let text = String::from_utf8(out).expect("utf-8");
        let first = text.lines().next().expect("a summary line");
        assert_eq!(
            first,
            "//p:t  no retry policy; set `retry = True` to enable"
        );
    }
}
