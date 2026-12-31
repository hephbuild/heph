//! What a run takes from its caller, and what crosses during the run
//! (`attached.proto`), except for its runner.

use crate::convert::{each, from_msg, missing, required, required_enum};
use crate::limits::STDIN_MAX_BYTES;
use crate::protocol::pb;
use anyhow::bail;
use hcore::process::{CallerState as _, Disposition, Signal};
use hplugin::driver::{Foreground, RunOptions, RunStdio, SignalReceiver};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::{Debug, Formatter};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

/// The options of a run as data. heph's own [`RunOptions`] also has the open
/// terminal, the channels and the hooks.
pub struct Options {
    pub cwd: Option<PathBuf>,
    pub base_env: Option<Vec<(OsString, OsString)>>,
    pub args: Option<Vec<OsString>>,
    pub stdio: Stdio,
}

/// Shows only the keys of the environment, because a value may be a secret of the
/// caller.
impl Debug for Options {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            cwd,
            base_env,
            args,
            stdio,
        } = self;
        let keys = base_env
            .as_ref()
            .map(|env| env.iter().map(|(key, _)| key).collect::<Vec<_>>());
        f.debug_struct("Options")
            .field("cwd", cwd)
            .field("base_env_keys", &keys)
            .field("args", args)
            .field("stdio", stdio)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stdio {
    Captured,
    Inherited(Caller),
    /// The terminal's device, which the plugin opens itself.
    Terminal {
        path: PathBuf,
        caller: Caller,
    },
}

/// What the process would have if the user started it without heph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub dispositions: Vec<(Signal, Disposition)>,
    pub nofile: Option<u64>,
    pub blocked: Vec<Signal>,
}

impl Caller {
    fn of(fg: &Foreground) -> Self {
        Self {
            dispositions: fg.dispositions().to_vec(),
            nofile: fg.nofile(),
            blocked: fg.blocked().to_vec(),
        }
    }

    /// heph's own type for it, with `signals` from [`NextInput::Signal`].
    pub fn foreground(self, signals: SignalReceiver) -> Foreground {
        let Self {
            dispositions,
            nofile,
            blocked,
        } = self;
        Foreground::new(signals, dispositions)
            .with_nofile(nofile)
            .with_blocked(blocked)
    }
}

impl Options {
    /// The data of `options`, or `None` for the run of a build. `terminal` is the
    /// device of the terminal that a [`RunStdio::Pty`] has open. Every other run
    /// must pass `None` for it.
    pub fn of(options: &RunOptions, terminal: Option<&Path>) -> anyhow::Result<Option<Self>> {
        let stdio = match (&options.stdio, terminal) {
            (RunStdio::Pty(pty), Some(path)) => Stdio::Terminal {
                path: path.to_owned(),
                caller: Caller::of(&pty.foreground),
            },
            (RunStdio::Pty(_), None) => bail!("the run is on a terminal without a path"),
            (_, Some(path)) => {
                bail!("the run is on no terminal, and has the path of one: {path:?}")
            }
            (RunStdio::Captured, None) => Stdio::Captured,
            (RunStdio::Inherit(fg), None) => Stdio::Inherited(Caller::of(fg)),
            (other, None) => bail!("a run with its streams on {other:?} does not cross"),
        };
        Ok((!options.is_default()).then(|| Self {
            cwd: options.cwd.clone(),
            base_env: options.base_env.clone(),
            args: options.args.clone(),
            stdio,
        }))
    }
}

pub(super) fn options_to_pb(o: Options) -> anyhow::Result<pb::RunOptions> {
    use pb::run_options::{Captured, Inherited, Stdio as Pb, Terminal};
    let Options {
        cwd,
        base_env,
        args,
        stdio,
    } = o;
    Ok(pb::RunOptions {
        cwd: cwd
            .map(|p| {
                check_absolute_bytes(p.as_os_str().as_bytes(), "RunOptions.cwd")?;
                anyhow::Ok(p.into_os_string().into_vec())
            })
            .transpose()?,
        base_env: base_env
            .map(|vars| {
                anyhow::Ok(pb::EnvList {
                    vars: each(vars, "EnvList.vars", env_var_to_pb)?,
                    __buffa_unknown_fields: Default::default(),
                })
            })
            .transpose()?
            .into(),
        args: args
            .map(|args| pb::ArgList {
                args: args.into_iter().map(OsString::into_vec).collect(),
                __buffa_unknown_fields: Default::default(),
            })
            .into(),
        stdio: Some(match stdio {
            Stdio::Captured => Pb::from(Captured {
                __buffa_unknown_fields: Default::default(),
            }),
            Stdio::Inherited(caller) => Pb::from(Inherited {
                caller: caller_to_pb(caller)?.into(),
                __buffa_unknown_fields: Default::default(),
            }),
            Stdio::Terminal { path, caller } => Pb::from(Terminal {
                path: super::path_to_pb(&path, "RunOptions.Terminal.path")?,
                caller: caller_to_pb(caller)?.into(),
                __buffa_unknown_fields: Default::default(),
            }),
        }),
        __buffa_unknown_fields: Default::default(),
    })
}

pub(super) fn options_from_pb(o: pb::RunOptions) -> anyhow::Result<Options> {
    use pb::run_options::{Captured, Inherited, Stdio as Pb, Terminal};
    let pb::RunOptions {
        cwd,
        base_env,
        args,
        stdio,
        __buffa_unknown_fields: _,
    } = o;
    Ok(Options {
        cwd: cwd
            .map(|p| {
                check_absolute_bytes(&p, "RunOptions.cwd")?;
                anyhow::Ok(PathBuf::from(OsString::from_vec(p)))
            })
            .transpose()?,
        base_env: base_env
            .into_option()
            .map(|env| {
                let pb::EnvList {
                    vars,
                    __buffa_unknown_fields: _,
                } = env;
                each(vars, "EnvList.vars", env_var_from_pb)
            })
            .transpose()?,
        args: args.into_option().map(|args| {
            let pb::ArgList {
                args,
                __buffa_unknown_fields: _,
            } = args;
            args.into_iter().map(OsString::from_vec).collect()
        }),
        stdio: match required(stdio, "RunOptions.stdio")? {
            Pb::Captured(captured) => {
                let Captured {
                    __buffa_unknown_fields: _,
                } = *captured;
                Stdio::Captured
            }
            Pb::Inherited(inherited) => {
                let Inherited {
                    caller,
                    __buffa_unknown_fields: _,
                } = *inherited;
                Stdio::Inherited(from_msg(
                    caller,
                    "RunOptions.Inherited.caller",
                    caller_from_pb,
                )?)
            }
            Pb::Terminal(terminal) => {
                let Terminal {
                    path,
                    caller,
                    __buffa_unknown_fields: _,
                } = *terminal;
                Stdio::Terminal {
                    path: super::path_from_pb(path, "RunOptions.Terminal.path")?,
                    caller: from_msg(caller, "RunOptions.Terminal.caller", caller_from_pb)?,
                }
            }
        },
    })
}

/// Like `check_absolute`, for a path that need not be UTF-8.
pub(in crate::convert) fn check_absolute_bytes(
    path: &[u8],
    field: &'static str,
) -> anyhow::Result<()> {
    if !path.starts_with(b"/") {
        bail!(
            "{field} is {:?}, which is no absolute path",
            String::from_utf8_lossy(path)
        );
    }
    Ok(())
}

pub fn env_var_to_pb((key, value): (OsString, OsString)) -> anyhow::Result<pb::EnvVar> {
    check_key(key.as_bytes())?;
    Ok(pb::EnvVar {
        key: Some(key.into_vec()),
        value: Some(value.into_vec()),
        __buffa_unknown_fields: Default::default(),
    })
}

/// The error doesn't show the key, because the text after a `=` in it may be a
/// value. A key with a `=` crosses, because an environment can hold `=C:`. The
/// code that starts a process with it decides what to do about it.
pub(in crate::convert) fn check_key(key: &[u8]) -> anyhow::Result<()> {
    if key.is_empty() {
        bail!("EnvVar.key is empty");
    }
    if key.contains(&0) {
        bail!("EnvVar.key has a zero byte in it");
    }
    Ok(())
}

pub fn env_var_from_pb(v: pb::EnvVar) -> anyhow::Result<(OsString, OsString)> {
    let pb::EnvVar {
        key,
        value,
        __buffa_unknown_fields: _,
    } = v;
    let key = required(key, "EnvVar.key")?;
    check_key(&key)?;
    Ok((
        OsString::from_vec(key),
        OsString::from_vec(value.unwrap_or_default()),
    ))
}

fn caller_to_pb(c: Caller) -> anyhow::Result<pb::CallerProcess> {
    let Caller {
        dispositions,
        nofile,
        blocked,
    } = c;
    check_dispositions(&dispositions)?;
    Ok(pb::CallerProcess {
        dispositions: dispositions
            .into_iter()
            .map(|(signal, disposition)| pb::SignalDispositionEntry {
                signal: Some(signal.as_raw()),
                disposition: Some(
                    match disposition {
                        Disposition::Default => pb::SignalDisposition::Default,
                        Disposition::Ignore => pb::SignalDisposition::Ignore,
                    }
                    .into(),
                ),
                __buffa_unknown_fields: Default::default(),
            })
            .collect(),
        nofile,
        blocked_signals: blocked.into_iter().map(Signal::as_raw).collect(),
        __buffa_unknown_fields: Default::default(),
    })
}

fn check_dispositions(dispositions: &[(Signal, Disposition)]) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for (signal, _) in dispositions {
        if !seen.insert(*signal) {
            bail!(
                "CallerProcess.dispositions has signal {} twice",
                signal.as_raw()
            );
        }
    }
    Ok(())
}

fn caller_from_pb(c: pb::CallerProcess) -> anyhow::Result<Caller> {
    let pb::CallerProcess {
        dispositions,
        nofile,
        blocked_signals,
        __buffa_unknown_fields: _,
    } = c;
    let dispositions: Vec<_> = each(dispositions, "CallerProcess.dispositions", |d| {
        let pb::SignalDispositionEntry {
            signal,
            disposition,
            __buffa_unknown_fields: _,
        } = d;
        let signal = required(signal, "SignalDispositionEntry.signal")?;
        let field = "SignalDispositionEntry.disposition";
        let disposition = match required_enum(disposition, field)? {
            pb::SignalDisposition::Default => Disposition::Default,
            pb::SignalDisposition::Ignore => Disposition::Ignore,
            pb::SignalDisposition::Unspecified => bail!(missing(field)),
        };
        Ok((Signal::from_raw(signal), disposition))
    })?;
    check_dispositions(&dispositions)?;
    Ok(Caller {
        dispositions,
        nofile,
        blocked: blocked_signals.into_iter().map(Signal::from_raw).collect(),
    })
}

// ---- During the run ----

/// Something that happened to the run's process, which the plugin reports to heph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// [`RunClock::start`](hplugin::driver::RunClock::start).
    ClockStarted,
    /// [`RunClock::stop`](hplugin::driver::RunClock::stop).
    ClockStopped,
    /// [`PtyStdio::stops`](hplugin::driver::PtyStdio::stops).
    Stopped,
    /// [`Foreground::on_exit`].
    Exited,
}

pub fn event_to_pb(e: Event) -> pb::EventRequest {
    use pb::event_request::{ClockStarted, ClockStopped, Event as Pb, Exited, Stopped};
    pb::EventRequest {
        event: Some(match e {
            Event::ClockStarted => Pb::from(ClockStarted::default()),
            Event::ClockStopped => Pb::from(ClockStopped::default()),
            Event::Stopped => Pb::from(Stopped::default()),
            Event::Exited => Pb::from(Exited::default()),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn event_from_pb(e: pb::EventRequest) -> anyhow::Result<Event> {
    use pb::event_request::Event as Pb;
    let pb::EventRequest {
        event,
        __buffa_unknown_fields: _,
    } = e;
    Ok(match required(event, "EventRequest.event")? {
        Pb::ClockStarted(_) => Event::ClockStarted,
        Pb::ClockStopped(_) => Event::ClockStopped,
        Pb::Stopped(_) => Event::Stopped,
        Pb::Exited(_) => Event::Exited,
    })
}

/// What heph has for the run's process. Each reply holds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextInput {
    Stdin(Vec<u8>),
    StdinEnd,
    Signal(Signal),
    Continue,
}

pub fn next_input_to_pb(i: NextInput) -> anyhow::Result<pb::NextInputReply> {
    use pb::next_input_reply::{Continue, Input, StdinEnd};
    Ok(pb::NextInputReply {
        input: Some(match i {
            NextInput::Stdin(bytes) => {
                check_stdin(&bytes)?;
                Input::Stdin(bytes)
            }
            NextInput::StdinEnd => Input::from(StdinEnd::default()),
            NextInput::Signal(signal) => Input::Signal(signal.as_raw()),
            NextInput::Continue => Input::from(Continue::default()),
        }),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn next_input_from_pb(i: pb::NextInputReply) -> anyhow::Result<NextInput> {
    use pb::next_input_reply::Input;
    let pb::NextInputReply {
        input,
        __buffa_unknown_fields: _,
    } = i;
    Ok(match required(input, "NextInputReply.input")? {
        Input::Stdin(bytes) => {
            check_stdin(&bytes)?;
            NextInput::Stdin(bytes)
        }
        Input::StdinEnd(_) => NextInput::StdinEnd,
        Input::Signal(signal) => NextInput::Signal(Signal::from_raw(signal)),
        Input::Cont(_) => NextInput::Continue,
    })
}

fn check_stdin(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.is_empty() || bytes.len() > STDIN_MAX_BYTES {
        bail!(
            "NextInputReply.stdin has {} bytes, and it has 1 to {STDIN_MAX_BYTES}",
            bytes.len()
        );
    }
    Ok(())
}
