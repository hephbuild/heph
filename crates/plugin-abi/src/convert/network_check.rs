//! A check of a connection by a driver (`driver.network_check`).

#[cfg(test)]
mod tests;

use super::def::{target_def_from_heph, target_def_to_pb};
use super::run::attached::{check_absolute_bytes, env_var_from_pb, env_var_to_pb};
use super::run::{path_from_pb, path_to_pb};
use super::{each, from_msg, not_empty, required};
use crate::agree::shown;
use crate::limits::{NETWORK_CHECK_SHOWN_BYTES, NETWORK_CHECK_STDOUT_MAX_BYTES};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{NetworkCheck, NetworkCheckRequest};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::time::Duration;

/// `run` is the position of heph's end of the check in the call's references. The
/// id of the run does not cross, as for `driver.run`.
pub fn network_check_to_pb(
    request: NetworkCheckRequest<'_>,
    run: u32,
) -> anyhow::Result<pb::NetworkCheckRequest> {
    take_apart!(let NetworkCheckRequest {
        request_id,
        run_id: _,
        target,
        sandbox_dir,
        ca_bundle,
        tree_root_path,
        cwd,
        base_env,
        host,
        helper,
        limit,
    } = request);
    let cwd = cwd.map(|cwd| cwd.into_os_string().into_vec());
    if let Some(cwd) = &cwd {
        check_absolute_bytes(cwd, "NetworkCheckRequest.cwd")?;
    }
    let base_env = base_env.map(|vars| {
        anyhow::Ok(pb::EnvList {
            vars: each(vars, "EnvList.vars", env_var_to_pb)?,
            __buffa_unknown_fields: Default::default(),
        })
    });
    Ok(pb::NetworkCheckRequest {
        request_id: (!request_id.is_empty()).then(|| request_id.to_owned()),
        target: target_def_to_pb(target)?.into(),
        run: Some(run),
        sandbox_dir: path_to_pb(&sandbox_dir, "NetworkCheckRequest.sandbox_dir")?,
        tree_root_path: path_to_pb(&tree_root_path, "NetworkCheckRequest.tree_root_path")?,
        cwd,
        base_env: base_env.transpose()?.into(),
        host: Some(host.to_owned()),
        helper: helper.to_vec(),
        limit_ms: Some(u64::try_from(limit.as_millis()).unwrap_or(u64::MAX)),
        ca_bundle: ca_bundle
            .map(|p| path_to_pb(&p, "NetworkCheckRequest.ca_bundle"))
            .transpose()?
            .flatten(),
        __buffa_unknown_fields: Default::default(),
    })
}

/// What [`NetworkCheckRequest`] borrows, and the rest of it.
///
/// It has no `Debug`, because [`base_env`](Self::base_env) can hold secrets.
pub struct AskedCheck {
    pub request_id: String,
    pub target: TargetDef,
    /// Which of the call's references is heph's end of the check.
    pub run: u32,
    pub sandbox_dir: PathBuf,
    pub ca_bundle: Option<PathBuf>,
    pub tree_root_path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub base_env: Option<Vec<(OsString, OsString)>>,
    pub host: String,
    pub helper: Vec<String>,
    pub limit: Duration,
}

impl AskedCheck {
    /// The request for the driver. `run_id` is the id of the check in this
    /// library.
    pub fn request<'a>(&'a self, run_id: &'a str) -> NetworkCheckRequest<'a> {
        made!(
            NetworkCheckRequest::new(
                target: &self.target,
                sandbox_dir: self.sandbox_dir.clone(),
                host: &self.host,
                helper: &self.helper,
            ) {
                request_id: &self.request_id,
                run_id,
                ca_bundle: self.ca_bundle.clone(),
                tree_root_path: self.tree_root_path.clone(),
                cwd: self.cwd.clone(),
                base_env: self.base_env.clone(),
                limit: self.limit,
            }
        )
    }
}

pub fn network_check_from_pb(r: pb::NetworkCheckRequest) -> anyhow::Result<AskedCheck> {
    let pb::NetworkCheckRequest {
        request_id,
        target,
        run,
        sandbox_dir,
        tree_root_path,
        cwd,
        base_env,
        host,
        helper,
        limit_ms,
        ca_bundle,
        __buffa_unknown_fields: _,
    } = r;
    if let Some(cwd) = &cwd {
        check_absolute_bytes(cwd, "NetworkCheckRequest.cwd")?;
    }
    if helper.first().is_none_or(String::is_empty) {
        bail!("NetworkCheckRequest.helper names no program");
    }
    let base_env = base_env.into_option().map(|env| {
        let pb::EnvList {
            vars,
            __buffa_unknown_fields: _,
        } = env;
        each(vars, "EnvList.vars", env_var_from_pb).context("NetworkCheckRequest.base_env")
    });
    Ok(AskedCheck {
        request_id: request_id.unwrap_or_default(),
        target: from_msg(target, "NetworkCheckRequest.target", target_def_from_heph)?,
        run: required(run, "NetworkCheckRequest.run")?,
        sandbox_dir: path_from_pb(sandbox_dir, "NetworkCheckRequest.sandbox_dir")?,
        ca_bundle: ca_bundle
            .map(|p| path_from_pb(Some(p), "NetworkCheckRequest.ca_bundle"))
            .transpose()?,
        tree_root_path: path_from_pb(tree_root_path, "NetworkCheckRequest.tree_root_path")?,
        cwd: cwd.map(|cwd| PathBuf::from(OsString::from_vec(cwd))),
        base_env: base_env.transpose()?,
        host: not_empty(host, "NetworkCheckRequest.host")?,
        helper,
        limit: Duration::from_millis(required(limit_ms, "NetworkCheckRequest.limit_ms")?),
    })
}

pub fn network_check_reply_to_pb(came: NetworkCheck) -> anyhow::Result<pb::NetworkCheckReply> {
    use pb::network_check_reply::{Came, FromHeph, Ran, Refused};
    let came: Came = match came {
        NetworkCheck::FromHeph => FromHeph {
            __buffa_unknown_fields: Default::default(),
        }
        .into(),
        variant!(NetworkCheck::Ran { stdout, unset_env }) => {
            check_stdout(&stdout)?;
            Ran {
                stdout: Some(stdout),
                unset_env,
                __buffa_unknown_fields: Default::default(),
            }
            .into()
        }
        variant!(NetworkCheck::Refused { reason, said }) => Refused {
            reason: Some(reason),
            said: (!said.is_empty()).then_some(said),
            __buffa_unknown_fields: Default::default(),
        }
        .into(),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("the driver's answer is one that does not cross"),
    };
    Ok(pb::NetworkCheckReply {
        came: Some(came),
        __buffa_unknown_fields: Default::default(),
    })
}

/// An answer with a part that this side does not know is a refusal: the part could
/// say that the helper did not run where the target's command runs.
pub fn network_check_reply_from_pb(r: pb::NetworkCheckReply) -> anyhow::Result<NetworkCheck> {
    use pb::network_check_reply::{Came, FromHeph, Ran, Refused};
    let newer = || NetworkCheck::refused("the driver's answer is one that this heph does not know");
    let pb::NetworkCheckReply {
        came,
        __buffa_unknown_fields: rest,
    } = r;
    if !rest.is_empty() {
        return Ok(newer());
    }
    Ok(match came {
        None => newer(),
        Some(Came::FromHeph(from_heph)) => {
            let FromHeph {
                __buffa_unknown_fields: rest,
            } = *from_heph;
            if !rest.is_empty() {
                return Ok(newer());
            }
            NetworkCheck::FromHeph
        }
        Some(Came::Ran(ran)) => {
            let Ran {
                stdout,
                unset_env,
                __buffa_unknown_fields: rest,
            } = *ran;
            if !rest.is_empty() {
                return Ok(newer());
            }
            let stdout = stdout.unwrap_or_default();
            check_stdout(&stdout)?;
            NetworkCheck::ran(stdout, names(unset_env)?)
        }
        Some(Came::Refused(refused)) => {
            let Refused {
                reason,
                said,
                __buffa_unknown_fields: _,
            } = *refused;
            let reason = reason.filter(|reason| !reason.trim().is_empty());
            let reason = reason.unwrap_or_else(|| "the driver gives no reason".to_owned());
            NetworkCheck::refused_saying(
                shown(&reason, NETWORK_CHECK_SHOWN_BYTES),
                last(said.unwrap_or_default()),
            )
        }
    })
}

/// The end of `said`, where a program says why it failed. The command that shows
/// it escapes the control characters, and a line end has to stay one until then.
fn last(mut said: String) -> String {
    let over = said.len().saturating_sub(NETWORK_CHECK_SHOWN_BYTES);
    said.drain(..said.ceil_char_boundary(over));
    said
}

fn check_stdout(stdout: &str) -> anyhow::Result<()> {
    if stdout.len() > NETWORK_CHECK_STDOUT_MAX_BYTES {
        bail!(
            "Ran.stdout has {} bytes, and at most {NETWORK_CHECK_STDOUT_MAX_BYTES} are allowed",
            stdout.len()
        );
    }
    Ok(())
}

/// The error does not show a wrong name, because the text after a `=` can be a
/// value.
fn names(unset_env: Vec<String>) -> anyhow::Result<BTreeSet<String>> {
    let count = unset_env.len();
    let wrong =
        |name: &String| name.is_empty() || name.contains(|c: char| c == '=' || c.is_control());
    if unset_env.iter().any(wrong) {
        bail!("Ran.unset_env has an entry that is no name of a variable");
    }
    let names: BTreeSet<_> = unset_env.into_iter().collect();
    if names.len() != count {
        bail!("Ran.unset_env has a name twice");
    }
    Ok(names)
}
