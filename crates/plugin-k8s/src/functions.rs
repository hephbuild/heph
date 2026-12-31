//! `heph.k8s.*`: the k8s plugin's BUILD functions.
//!
//! `exec_credential` only presents a credential; it does not acquire one. It
//! names the `kubernetes` helper and the kubeconfig user, and heph writes a
//! users-only kubeconfig whose user's `exec` calls back into heph. So any
//! credential yielding a token (an OIDC source, a Rancher token,
//! `heph.gcp.access_token`) reaches `kubectl`. Several such credentials on one
//! target are one kubeconfig with one user each (the presenter's merge).
//!
//! The cluster (server, CA, context) is not a credential. It stays an artifact
//! that the consumer lists after this file
//! (`KUBECONFIG=$KUBECONFIG:cluster.yaml`), and kubectl merges the two. GKE and
//! EKS need none of this: their vendors' kubeconfigs already name their own exec
//! plugins.
//!
//! The function is pure: it reads only its arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{presentation_ty_with, pure_fn, req_string};
use hplugin::credential::helper_dict_ty;
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;

/// The BUILD functions of the k8s plugin, named `plugin` (its configured name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![pure_fn(
        plugin,
        "exec_credential",
        vec![Param::required("user", ParamType::String)],
        presentation_ty_with(helper_dict_ty(
            crate::COMPONENT,
            &crate::kubernetes_helper_fields(),
        )),
        "A presentation for clusters with no vendor exec plugin (generic OIDC, Rancher, \
         on-prem): heph writes a kubeconfig holding only `users: [<user>]`, whose `exec` \
         runs heph's `kubernetes` helper, so kubectl asks heph for the credential's token as \
         it needs one, and puts its path in `KUBECONFIG`. Several on one target are one \
         kubeconfig with each `user`; two naming one `user` are refused. List the cluster \
         artifact after it (`KUBECONFIG=$KUBECONFIG:cluster.yaml`) and kubectl merges the \
         two. The credential must yield a token. GKE and EKS use their vendors' own \
         kubeconfigs instead (docs/plugins/k8s.md).",
        exec_credential,
    )]
}

/// `{"helper": {"presenter": "k8s.kubernetes", "user": <user>}}`: the
/// presenter writes the kubeconfig and sets `KUBECONFIG`.
fn exec_credential(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.exec_credential");
    let user = req_string(args, &func, "user")?;
    Ok(Value::Map(HashMap::from([(
        "helper".to_string(),
        Value::Map(HashMap::from([
            (
                "presenter".to_string(),
                Value::String(format!("{}.kubernetes", crate::PLUGIN)),
            ),
            ("user".to_string(), Value::String(user)),
        ])),
    )])))
}

#[cfg(test)]
mod tests;
