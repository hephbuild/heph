//! Exec runners (`runner.proto`), and how a run asks heph for its own
//! (`PrepareExec*` in `attached.proto`).
//!
//! `runner.shutdown` says nothing in either direction, so it has nothing here.

#[cfg(test)]
mod tests;

use super::addr::{addr_from_pb, addr_to_pb};
use super::run::attached::{check_absolute_bytes, check_key, env_var_from_pb, env_var_to_pb};
use super::run::{path_from_pb, path_to_pb};
use super::value::{Templates, json_from_pb, json_to_pb};
use super::{each, from_msg, not_empty, required};
use crate::limits::RUNNER_CAS_MAX_BYTES;
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hexecrunner::client::{ClientEndpoint, ClientRoute};
use hexecrunner::registry::{ExecRunner, Network, RunnerCtx};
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

/// Fails for a command that no process can be started from. heph's own type
/// allows one, and only the start of the process finds it.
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

/// Of two variables with one key the later one holds, as when a process is
/// started. The receiver gets one, so it does not need to know this rule.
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
            // These belong to one call, not to the environment.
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

/// Removes from `env` each variable whose name no process can be given. One such
/// variable would fail the conversion of the whole command. A target can get one
/// from heph's own environment (`pass_env = ["*"]`), and heph's own spawn leaves
/// it out.
pub fn drop_unnameable(env: &mut Vec<(OsString, OsString)>) {
    env.retain(|(key, _)| {
        let key = key.as_bytes();
        check_key(key).is_ok() && !key.contains(&b'=')
    });
}

fn config_to_pb(config: &serde_json::Value) -> anyhow::Result<pb::Value> {
    json_to_pb(config, Templates::Refused)
}

fn config_from_pb(config: pb::Value) -> anyhow::Result<serde_json::Value> {
    json_from_pb(config, Templates::Refused)
}

fn visible_dirs_to_pb(dirs: &[PathBuf], field: &'static str) -> anyhow::Result<Vec<String>> {
    let mut dirs: Vec<String> = each(dirs, field, |dir| required(path_to_pb(dir, field)?, field))?;
    dirs.sort_unstable();
    dirs.dedup();
    Ok(dirs)
}

/// Refuses directories that are not sorted, or are there twice. Otherwise one
/// environment could arrive in two forms and count as two.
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

/// heph's type can hold any IP address, and the message allows only one.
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

/// An answer that does not cross fails the call, and heph treats a failed call
/// as "unreachable".
pub fn host_route_reply_to_pb(r: ClientRoute) -> anyhow::Result<pb::HostRouteReply> {
    use pb::host_route_reply::{Direct, Route, Unreachable};
    let route = match r {
        ClientRoute::Direct => Route::from(Direct {
            __buffa_unknown_fields: Default::default(),
        }),
        variant!(ClientRoute::Unreachable { reason }) => Route::from(Unreachable {
            // In the runner's own words. Failing the call instead would replace
            // them with the error of the call.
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

// ---- `runner.start` ----

pub fn start_to_pb(e: Environment) -> anyhow::Result<pb::RunnerStartRequest> {
    let Environment {
        addr,
        fingerprint,
        config,
        visible_dirs,
    } = e;
    Ok(pb::RunnerStartRequest {
        addr: addr_to_pb(&addr).context("RunnerStartRequest.addr")?.into(),
        fingerprint: Some(not_empty(
            Some(fingerprint),
            "RunnerStartRequest.fingerprint",
        )?),
        config: config_to_pb(&config)
            .context("RunnerStartRequest.config")?
            .into(),
        visible_dirs: visible_dirs_to_pb(&visible_dirs, "RunnerStartRequest.visible_dirs")?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn start_from_pb(r: pb::RunnerStartRequest) -> anyhow::Result<Environment> {
    let pb::RunnerStartRequest {
        addr,
        fingerprint,
        config,
        visible_dirs,
        __buffa_unknown_fields: _,
    } = r;
    Ok(Environment {
        addr: from_msg(addr, "RunnerStartRequest.addr", addr_from_pb)?,
        fingerprint: not_empty(fingerprint, "RunnerStartRequest.fingerprint")?,
        config: from_msg(config, "RunnerStartRequest.config", config_from_pb)?,
        visible_dirs: visible_dirs_from_pb(visible_dirs, "RunnerStartRequest.visible_dirs")?,
    })
}

// ---- `runner.network` ----

pub fn network_to_pb(e: Environment) -> anyhow::Result<pb::RunnerNetworkRequest> {
    let Environment {
        addr,
        fingerprint,
        config,
        visible_dirs,
    } = e;
    Ok(pb::RunnerNetworkRequest {
        addr: addr_to_pb(&addr)
            .context("RunnerNetworkRequest.addr")?
            .into(),
        fingerprint: Some(not_empty(
            Some(fingerprint),
            "RunnerNetworkRequest.fingerprint",
        )?),
        config: config_to_pb(&config)
            .context("RunnerNetworkRequest.config")?
            .into(),
        visible_dirs: visible_dirs_to_pb(&visible_dirs, "RunnerNetworkRequest.visible_dirs")?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn network_from_pb(r: pb::RunnerNetworkRequest) -> anyhow::Result<Environment> {
    let pb::RunnerNetworkRequest {
        addr,
        fingerprint,
        config,
        visible_dirs,
        __buffa_unknown_fields: _,
    } = r;
    Ok(Environment {
        addr: from_msg(addr, "RunnerNetworkRequest.addr", addr_from_pb)?,
        fingerprint: not_empty(fingerprint, "RunnerNetworkRequest.fingerprint")?,
        config: from_msg(config, "RunnerNetworkRequest.config", config_from_pb)?,
        visible_dirs: visible_dirs_from_pb(visible_dirs, "RunnerNetworkRequest.visible_dirs")?,
    })
}

/// Fails for variables: a path does not say on whose machine the file is, so
/// only the certificates themselves cross.
pub fn network_reply_to_pb(n: Network) -> anyhow::Result<pb::RunnerNetworkReply> {
    use pb::runner_network_reply::{OtherMachine, ThisMachine, Unknown};
    let network = match n {
        variant!(Network::ThisMachine { env, cas }) => {
            if !env.is_empty() {
                bail!("a plugin's runner answers with CA certificates, and not with variables");
            }
            check_cas(&cas)?;
            pb::runner_network_reply::Network::from(ThisMachine {
                cas: Some(cas),
                __buffa_unknown_fields: Default::default(),
            })
        }
        Network::OtherMachine => OtherMachine {
            __buffa_unknown_fields: Default::default(),
        }
        .into(),
        variant!(Network::Unknown { reason }) => Unknown {
            reason: Some(reason),
            __buffa_unknown_fields: Default::default(),
        }
        .into(),
        _ => bail!("the runner's answer is one that does not cross"),
    };
    Ok(pb::RunnerNetworkReply {
        network: Some(network),
        __buffa_unknown_fields: Default::default(),
    })
}

/// An answer with a part that this side does not know is [`Network::Unknown`].
/// The part could say that the targets are not on this machine after all.
pub fn network_reply_from_pb(r: pb::RunnerNetworkReply) -> anyhow::Result<Network> {
    use pb::runner_network_reply::{Network as Reply, OtherMachine, ThisMachine, Unknown};
    let newer = || Network::unknown("its answer is one that this heph does not know");
    let pb::RunnerNetworkReply {
        network,
        __buffa_unknown_fields: rest,
    } = r;
    if !rest.is_empty() {
        return Ok(newer());
    }
    Ok(match network {
        None => newer(),
        Some(Reply::ThisMachine(this)) => {
            let ThisMachine {
                cas,
                __buffa_unknown_fields: rest,
            } = *this;
            if !rest.is_empty() {
                return Ok(newer());
            }
            let cas = cas.unwrap_or_default();
            check_cas(&cas)?;
            Network::this_machine(cas)
        }
        Some(Reply::OtherMachine(other)) => {
            let OtherMachine {
                __buffa_unknown_fields: _,
            } = *other;
            Network::OtherMachine
        }
        Some(Reply::Unknown(unknown)) => {
            let Unknown {
                reason,
                __buffa_unknown_fields: _,
            } = *unknown;
            let reason = reason.filter(|reason| !reason.trim().is_empty());
            Network::unknown(reason.unwrap_or_else(|| "it gives no reason".to_owned()))
        }
    })
}

fn check_cas(cas: &[u8]) -> anyhow::Result<()> {
    if cas.len() > RUNNER_CAS_MAX_BYTES {
        bail!(
            "ThisMachine.cas has {} bytes, and at most {RUNNER_CAS_MAX_BYTES} are allowed",
            cas.len()
        );
    }
    Ok(())
}

// ---- `run.prepare_exec` ----

/// What a run asks heph: its command, in the environment of its runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareExec {
    /// The origin of the input that stands for the runner. It is not the
    /// runner's address: heph takes only a runner input of the target's def.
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

/// `command` is final, and its `PATH` is complete. heph has already used the
/// `supplies_environment` of its own [`PrepareOutcome`](hexecrunner::PrepareOutcome)
/// to build that `PATH`, so the field does not cross.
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
