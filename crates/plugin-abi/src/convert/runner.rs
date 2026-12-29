//! Exec runners (`runner.proto`), and how a run asks heph for its own
//! (`PrepareExec*` in `attached.proto`).
//!
//! `runner.shutdown` says nothing in either direction, so it has nothing here.

#[cfg(test)]
mod tests;

use super::addr::{addr_from_pb, addr_to_pb};
use super::run::attached::{check_absolute_bytes, check_key, env_var_from_pb, env_var_to_pb};
use super::run::{path_from_pb, path_to_pb};
use super::value::{Templates, value_from_pb, value_to_pb};
use super::{each, from_msg, not_empty, required};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hcore::htvalue::Value;
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, RunnerCtx};
use hexecrunner::{PathPolicy, SpecRewrite};
use hmodel::htaddr::{Addr, parse_addr};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

// ---- What a plugin says about one ----

/// What heph knows of a runner without a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declared {
    pub supplies_environment: bool,
    pub pins_presented_files: bool,
}

impl Declared {
    pub fn of(runner: &dyn ExecRunner) -> Self {
        Self {
            supplies_environment: runner.supplies_environment(),
            pins_presented_files: runner.pins_presented_files(),
        }
    }
}

pub fn runner_decl_to_pb(d: Declared) -> pb::RunnerDecl {
    let Declared {
        supplies_environment,
        pins_presented_files,
    } = d;
    pb::RunnerDecl {
        supplies_environment: Some(supplies_environment),
        pins_presented_files: Some(pins_presented_files),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn runner_decl_from_pb(d: pb::RunnerDecl) -> Declared {
    let pb::RunnerDecl {
        supplies_environment,
        pins_presented_files,
        __buffa_unknown_fields: _,
    } = d;
    Declared {
        supplies_environment: supplies_environment.unwrap_or(false),
        pins_presented_files: pins_presented_files.unwrap_or(true),
    }
}

// ---- A command ----

/// Fails for what no process can be started from, which today is found out at
/// the start.
pub fn command_to_pb(c: SpecRewrite) -> anyhow::Result<pb::Command> {
    take_apart!(let SpecRewrite {
        program,
        args,
        env,
        cwd,
    } = c);
    check_command(&program, &cwd)?;
    Ok(pb::Command {
        program: Some(program.into_os_string().into_vec()),
        args: args.into_iter().map(OsString::into_vec).collect(),
        env: each(once_each(env), "Command.env", env_var_to_pb)?,
        cwd: Some(cwd.into_os_string().into_vec()),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn command_from_pb(c: pb::Command) -> anyhow::Result<SpecRewrite> {
    let pb::Command {
        program,
        args,
        env,
        cwd,
        __buffa_unknown_fields: _,
    } = c;
    let path = |bytes| PathBuf::from(OsString::from_vec(bytes));
    let program = path(required(program, "Command.program")?);
    let cwd = path(required(cwd, "Command.cwd")?);
    check_command(&program, &cwd)?;
    let env: Vec<_> = each(env, "Command.env", env_var_from_pb)?;
    Ok(made!(SpecRewrite::new(
        program,
        args: args.into_iter().map(OsString::from_vec).collect(),
        env: once_each(env).into_iter().collect(),
        cwd,
    )))
}

fn check_command(program: &Path, cwd: &Path) -> anyhow::Result<()> {
    if program.as_os_str().is_empty() {
        bail!("Command.program is empty");
    }
    check_absolute_bytes(cwd.as_os_str().as_bytes(), "Command.cwd")
}

/// Of two with one key the later one holds, as when a process is started. A
/// receiver never has to know, whichever of them it would look at.
fn once_each(env: Vec<(OsString, OsString)>) -> BTreeMap<OsString, OsString> {
    env.into_iter().collect()
}

// ---- The environment ----

/// Which environment a call is about.
#[derive(Debug, Clone, PartialEq)]
pub struct Environment {
    pub addr: Addr,
    pub fingerprint: String,
    /// `config` of the `runner.json`, null where the file has none.
    pub config: serde_json::Value,
    /// In any order. They cross in the order of their bytes, each once.
    pub visible_dirs: Vec<PathBuf>,
}

impl Environment {
    /// The one that `ctx` is about. Fails for an address that no target has.
    pub fn of(ctx: &RunnerCtx<'_>) -> anyhow::Result<Self> {
        take_apart!(let RunnerCtx {
            addr,
            fingerprint,
            config,
            visible_dirs,
            // What belongs to one call, and not to the environment.
            request_id: _,
            ctoken: _,
            tty: _,
        } = ctx);
        Ok(Self {
            addr: parse_addr(addr)
                .with_context(|| format!("the address of the runner {addr:?}"))?,
            fingerprint: (*fingerprint).to_owned(),
            config: (*config).clone(),
            visible_dirs: visible_dirs.to_vec(),
        })
    }
}

/// Takes out of `env` what no process can be given: it would fail the whole
/// command, and a target may have it from heph's own environment
/// (`pass_env = ["*"]`), where today's spawn leaves it out.
pub fn drop_unnameable(env: &mut Vec<(OsString, OsString)>) {
    env.retain(|(key, _)| {
        let key = key.as_bytes();
        check_key(key).is_ok() && !key.contains(&b'=')
    });
}

/// `config` as it crosses.
fn config_to_pb(config: &serde_json::Value) -> anyhow::Result<pb::Value> {
    value_to_pb(&value_of_json(config)?, Templates::Refused)
}

fn config_from_pb(config: pb::Value) -> anyhow::Result<serde_json::Value> {
    json_of_value(value_from_pb(config, Templates::Refused)?)
}

fn value_of_json(v: &serde_json::Value) -> anyhow::Result<Value> {
    use serde_json::Value as Json;
    Ok(match v {
        Json::Null => Value::Null(),
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(u) = n.as_u64() {
                Value::Uint(u)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                bail!("{n} is a number that does not cross")
            }
        }
        Json::String(s) => Value::String(s.clone()),
        Json::Array(items) => Value::List(
            items
                .iter()
                .map(value_of_json)
                .collect::<anyhow::Result<_>>()?,
        ),
        Json::Object(entries) => Value::Map(
            entries
                .iter()
                .map(|(k, v)| Ok((k.clone(), value_of_json(v)?)))
                .collect::<anyhow::Result<_>>()?,
        ),
    })
}

fn json_of_value(v: Value) -> anyhow::Result<serde_json::Value> {
    use serde_json::Value as Json;
    Ok(match v {
        Value::Null() => Json::Null,
        Value::Bool(b) => Json::Bool(b),
        Value::Int(i) => Json::from(i),
        Value::Uint(u) => Json::from(u),
        Value::Float(f) => match serde_json::Number::from_f64(f) {
            Some(n) => Json::Number(n),
            None => bail!("{f} is a number that no `runner.json` can hold"),
        },
        Value::String(s) => Json::String(s),
        Value::List(items) => Json::Array(
            items
                .into_iter()
                .map(json_of_value)
                .collect::<anyhow::Result<_>>()?,
        ),
        Value::Map(entries) => Json::Object(
            entries
                .into_iter()
                .map(|(k, v)| Ok((k, json_of_value(v)?)))
                .collect::<anyhow::Result<_>>()?,
        ),
        Value::Template(_) => bail!("a `runner.json` holds no split reference"),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a value of a kind that this plugin does not know"),
    })
}

fn visible_dirs_to_pb(dirs: &[PathBuf], field: &'static str) -> anyhow::Result<Vec<String>> {
    let mut dirs: Vec<String> = each(dirs, field, |dir| required(path_to_pb(dir, field)?, field))?;
    dirs.sort_unstable();
    dirs.dedup();
    Ok(dirs)
}

/// Another order would make one environment two.
fn visible_dirs_from_pb(dirs: Vec<String>, field: &'static str) -> anyhow::Result<Vec<PathBuf>> {
    for (dir, next) in dirs.iter().zip(dirs.iter().skip(1)) {
        if dir >= next {
            bail!("{field} has {next:?} after {dir:?}, and they are sorted and each there once");
        }
    }
    each(dirs, field, |dir| path_from_pb(Some(dir), field))
}

// ---- `runner.prepare` ----

/// What a runner is asked to start a command in.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepare {
    pub request_id: Option<String>,
    pub environment: Environment,
    pub command: SpecRewrite,
    pub tty: bool,
}

pub fn prepare_to_pb(p: Prepare) -> anyhow::Result<pb::RunnerPrepareRequest> {
    let Prepare {
        request_id,
        environment:
            Environment {
                addr,
                fingerprint,
                config,
                visible_dirs,
            },
        command,
        tty,
    } = p;
    Ok(pb::RunnerPrepareRequest {
        request_id,
        addr: addr_to_pb(&addr)
            .context("RunnerPrepareRequest.addr")?
            .into(),
        fingerprint: Some(not_empty(
            Some(fingerprint),
            "RunnerPrepareRequest.fingerprint",
        )?),
        config: config_to_pb(&config)
            .context("RunnerPrepareRequest.config")?
            .into(),
        command: command_to_pb(command)
            .context("RunnerPrepareRequest.command")?
            .into(),
        tty: Some(tty),
        visible_dirs: visible_dirs_to_pb(&visible_dirs, "RunnerPrepareRequest.visible_dirs")?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn prepare_from_pb(p: pb::RunnerPrepareRequest) -> anyhow::Result<Prepare> {
    let pb::RunnerPrepareRequest {
        request_id,
        addr,
        fingerprint,
        config,
        command,
        tty,
        visible_dirs,
        __buffa_unknown_fields: _,
    } = p;
    Ok(Prepare {
        request_id,
        environment: Environment {
            addr: from_msg(addr, "RunnerPrepareRequest.addr", addr_from_pb)?,
            fingerprint: not_empty(fingerprint, "RunnerPrepareRequest.fingerprint")?,
            config: from_msg(config, "RunnerPrepareRequest.config", config_from_pb)?,
            visible_dirs: visible_dirs_from_pb(visible_dirs, "RunnerPrepareRequest.visible_dirs")?,
        },
        command: from_msg(command, "RunnerPrepareRequest.command", command_from_pb)?,
        tty: required(tty, "RunnerPrepareRequest.tty")?,
    })
}

pub fn prepare_reply_to_pb(command: SpecRewrite) -> anyhow::Result<pb::RunnerPrepareReply> {
    Ok(pb::RunnerPrepareReply {
        command: command_to_pb(command)
            .context("RunnerPrepareReply.command")?
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn prepare_reply_from_pb(r: pb::RunnerPrepareReply) -> anyhow::Result<SpecRewrite> {
    let pb::RunnerPrepareReply {
        command,
        __buffa_unknown_fields: _,
    } = r;
    from_msg(command, "RunnerPrepareReply.command", command_from_pb)
}

// ---- `runner.host_route` ----

/// How a target in `environment` reaches `endpoint`, as a question.
#[derive(Debug, Clone, PartialEq)]
pub struct HostRoute {
    pub environment: Environment,
    pub endpoint: ClientEndpoint,
}

pub fn host_route_to_pb(r: HostRoute) -> anyhow::Result<pb::HostRouteRequest> {
    let HostRoute {
        environment:
            Environment {
                addr,
                fingerprint,
                config,
                visible_dirs,
            },
        endpoint,
    } = r;
    Ok(pb::HostRouteRequest {
        addr: addr_to_pb(&addr).context("HostRouteRequest.addr")?.into(),
        fingerprint: Some(not_empty(
            Some(fingerprint),
            "HostRouteRequest.fingerprint",
        )?),
        config: config_to_pb(&config)
            .context("HostRouteRequest.config")?
            .into(),
        visible_dirs: visible_dirs_to_pb(&visible_dirs, "HostRouteRequest.visible_dirs")?,
        endpoint: endpoint_to_pb(endpoint)
            .context("HostRouteRequest.endpoint")?
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn host_route_from_pb(r: pb::HostRouteRequest) -> anyhow::Result<HostRoute> {
    let pb::HostRouteRequest {
        addr,
        fingerprint,
        config,
        visible_dirs,
        endpoint,
        __buffa_unknown_fields: _,
    } = r;
    Ok(HostRoute {
        environment: Environment {
            addr: from_msg(addr, "HostRouteRequest.addr", addr_from_pb)?,
            fingerprint: not_empty(fingerprint, "HostRouteRequest.fingerprint")?,
            config: from_msg(config, "HostRouteRequest.config", config_from_pb)?,
            visible_dirs: visible_dirs_from_pb(visible_dirs, "HostRouteRequest.visible_dirs")?,
        },
        endpoint: from_msg(endpoint, "HostRouteRequest.endpoint", endpoint_from_pb)?,
    })
}

fn endpoint_to_pb(e: ClientEndpoint) -> anyhow::Result<pb::HostEndpoint> {
    use pb::host_endpoint::{HelperSocket, Kind};
    let kind = match e {
        ClientEndpoint::Loopback(at) => Kind::from(loopback_to_pb(at)?),
        variant!(ClientEndpoint::HelperSocket { path, command }) => {
            check_absolute_bytes(path.as_os_str().as_bytes(), "HelperSocket.path")?;
            check_absolute_bytes(command.as_os_str().as_bytes(), "HelperSocket.command")?;
            Kind::from(HelperSocket {
                path: Some(path.into_os_string().into_vec()),
                command: Some(command.into_os_string().into_vec()),
                __buffa_unknown_fields: Default::default(),
            })
        }
        other => bail!("{other} is no endpoint that crosses"),
    };
    Ok(pb::HostEndpoint {
        kind: Some(kind),
        __buffa_unknown_fields: Default::default(),
    })
}

fn endpoint_from_pb(e: pb::HostEndpoint) -> anyhow::Result<ClientEndpoint> {
    use pb::host_endpoint::{HelperSocket, Kind};
    let pb::HostEndpoint {
        kind,
        __buffa_unknown_fields: _,
    } = e;
    Ok(match required(kind, "HostEndpoint.kind")? {
        Kind::Loopback(at) => ClientEndpoint::Loopback(loopback_from_pb(*at)?),
        Kind::HelperSocket(socket) => {
            let HelperSocket {
                path,
                command,
                __buffa_unknown_fields: _,
            } = *socket;
            let absolute = |bytes: Option<Vec<u8>>, field| {
                let bytes = required(bytes, field)?;
                check_absolute_bytes(&bytes, field)?;
                anyhow::Ok(PathBuf::from(OsString::from_vec(bytes)))
            };
            let path = absolute(path, "HelperSocket.path")?;
            ClientEndpoint::helper_socket(path, absolute(command, "HelperSocket.command")?)
        }
    })
}

const LOOPBACK_IP: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// heph's type can hold any address, and the message has one.
pub(super) fn loopback_to_pb(at: SocketAddr) -> anyhow::Result<pb::Loopback> {
    if at.ip() != IpAddr::V4(LOOPBACK_IP) {
        bail!("Loopback.ip is {}, and it is {LOOPBACK_IP}", at.ip());
    }
    if at.port() == 0 {
        bail!("Loopback.port is 0");
    }
    Ok(pb::Loopback {
        ip: Some(LOOPBACK_IP.to_string()),
        port: Some(at.port().into()),
        __buffa_unknown_fields: Default::default(),
    })
}

pub(super) fn loopback_from_pb(l: pb::Loopback) -> anyhow::Result<SocketAddr> {
    let pb::Loopback {
        ip,
        port,
        __buffa_unknown_fields: _,
    } = l;
    let ip = required(ip, "Loopback.ip")?;
    if ip != LOOPBACK_IP.to_string() {
        bail!("Loopback.ip is {ip:?}, and it is {LOOPBACK_IP}");
    }
    let port = required(port, "Loopback.port")?;
    match u16::try_from(port) {
        Ok(port) if port != 0 => Ok(SocketAddr::from((LOOPBACK_IP, port))),
        _ => bail!("Loopback.port is {port}, and it is from 1 to 65535"),
    }
}

/// An answer that does not cross fails the call, which heph takes for
/// "unreachable".
pub fn host_route_reply_to_pb(r: ClientRoute) -> anyhow::Result<pb::HostRouteReply> {
    use pb::host_route_reply::{Direct, Route, Unreachable};
    let route = match r {
        ClientRoute::Direct => Route::from(Direct {
            __buffa_unknown_fields: Default::default(),
        }),
        variant!(ClientRoute::Unreachable { reason }) => Route::from(Unreachable {
            // As the runner said it: a call that failed would say that instead.
            reason: Some(reason),
            __buffa_unknown_fields: Default::default(),
        }),
        _ => bail!("the runner's answer is one that does not cross"),
    };
    Ok(pb::HostRouteReply {
        route: Some(route),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn host_route_reply_from_pb(r: pb::HostRouteReply) -> anyhow::Result<ClientRoute> {
    use pb::host_route_reply::{Direct, Route, Unreachable};
    let pb::HostRouteReply {
        route,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(route, "HostRouteReply.route")? {
        Route::Direct(direct) => {
            let Direct {
                __buffa_unknown_fields: _,
            } = *direct;
            ClientRoute::Direct
        }
        Route::Unreachable(unreachable) => {
            let Unreachable {
                reason,
                __buffa_unknown_fields: _,
            } = *unreachable;
            ClientRoute::unreachable(required(reason, "Unreachable.reason")?)
        }
    })
}

// ---- `run.prepare_exec` ----

/// What a run asks heph: its command, in the environment of its runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareExec {
    /// The origin of the input that stands for the runner. Today a driver
    /// names the runner's address, and heph takes any.
    pub runner_origin_id: String,
    /// Its `PATH` starts with the driver's [`PathPolicy::prefix`](hexecrunner::PathPolicy::prefix).
    pub command: SpecRewrite,
    pub tty: bool,
    /// The rest of the driver's [`PathPolicy`](hexecrunner::PathPolicy).
    pub path_suffix: Vec<OsString>,
    pub path_fallback: Option<OsString>,
}

impl PrepareExec {
    pub fn new(
        runner_origin_id: String,
        command: SpecRewrite,
        path: &PathPolicy,
        tty: bool,
    ) -> Self {
        take_apart!(let PathPolicy {
            // In the command already.
            prefix: _,
            suffix,
            fallback,
        } = path);
        Self {
            runner_origin_id,
            command,
            tty,
            path_suffix: suffix.clone(),
            path_fallback: fallback.clone(),
        }
    }
}

pub fn prepare_exec_to_pb(p: PrepareExec) -> anyhow::Result<pb::PrepareExecRequest> {
    let PrepareExec {
        runner_origin_id,
        command,
        tty,
        path_suffix,
        path_fallback,
    } = p;
    Ok(pb::PrepareExecRequest {
        runner_origin_id: Some(not_empty(
            Some(runner_origin_id),
            "PrepareExecRequest.runner_origin_id",
        )?),
        command: command_to_pb(command)
            .context("PrepareExecRequest.command")?
            .into(),
        tty: Some(tty),
        path_suffix: path_suffix.into_iter().map(OsString::into_vec).collect(),
        path_fallback: path_fallback.map(OsString::into_vec),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn prepare_exec_from_pb(p: pb::PrepareExecRequest) -> anyhow::Result<PrepareExec> {
    let pb::PrepareExecRequest {
        runner_origin_id,
        command,
        tty,
        path_suffix,
        path_fallback,
        __buffa_unknown_fields: _,
    } = p;
    Ok(PrepareExec {
        runner_origin_id: not_empty(runner_origin_id, "PrepareExecRequest.runner_origin_id")?,
        command: from_msg(command, "PrepareExecRequest.command", command_from_pb)?,
        tty: required(tty, "PrepareExecRequest.tty")?,
        path_suffix: path_suffix.into_iter().map(OsString::from_vec).collect(),
        path_fallback: path_fallback.map(OsString::from_vec),
    })
}

/// `command` is final, its `PATH` put together: `supplies_environment` of
/// heph's own [`PrepareOutcome`](hexecrunner::PrepareOutcome) has done its
/// work by then, and does not cross.
pub fn prepare_exec_reply_to_pb(command: SpecRewrite) -> anyhow::Result<pb::PrepareExecReply> {
    Ok(pb::PrepareExecReply {
        command: command_to_pb(command)
            .context("PrepareExecReply.command")?
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn prepare_exec_reply_from_pb(r: pb::PrepareExecReply) -> anyhow::Result<SpecRewrite> {
    let pb::PrepareExecReply {
        command,
        __buffa_unknown_fields: _,
    } = r;
    from_msg(command, "PrepareExecReply.command", command_from_pb)
}
