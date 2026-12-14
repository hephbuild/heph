//! `heph.k8s.*`: the k8s plugin's BUILD functions (D3).
//!
//! `exec_credential` is presentation-side: it does not acquire anything. It
//! writes the `user` stanza of a kubeconfig whose `exec` calls back into heph
//! through the `kubernetes` helper, so any credential yielding a token (an
//! OIDC source, a Rancher token, `heph.gcp.access_token`) reaches `kubectl`.
//! The cluster (server, CA, context) is not a credential: it stays an artifact
//! the consumer lists beside this file (`KUBECONFIG=$KUBECONFIG:cluster.yaml`),
//! and kubectl merges the two (O10). GKE and EKS need none of this: their
//! vendors' kubeconfigs already name their own exec plugins.
//!
//! Pure: it reads only its arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{presentation_ty, pure_fn, req_string};
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;

/// The presented file's name: `${file:kubeconfig}` is its path.
pub const KUBECONFIG_FILE: &str = "kubeconfig";

/// The variable the file's path is put in, by default.
const ENV: &str = "KUBECONFIG";

/// The BUILD functions of the k8s plugin, named `plugin` (its configured name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![pure_fn(
        plugin,
        "exec_credential",
        vec![
            Param::required("user", ParamType::String),
            Param::optional("env", ParamType::String, Value::String(ENV.to_string())),
        ],
        presentation_ty(),
        "A presentation for clusters with no vendor exec plugin (generic OIDC, Rancher, \
         on-prem): a kubeconfig holding only `users: [<user>]`, whose `exec` runs heph's \
         `kubernetes` helper, so kubectl asks heph for the credential's token as it needs \
         one. Its path is put in `env` (default `KUBECONFIG`); list the cluster artifact \
         after it (`KUBECONFIG=$KUBECONFIG:cluster.yaml`) and kubectl merges the two. The \
         credential must yield a token. GKE and EKS use their vendors' own kubeconfigs \
         instead (docs/plugins/k8s.md).",
        exec_credential,
    )]
}

fn exec_credential(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.exec_credential");
    let user = req_string(args, &func, "user")?;
    let env = req_string(args, &func, "env")?;
    if !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || env.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        anyhow::bail!("{func}: `env` must be an environment variable name, got {env:?}");
    }
    Ok(Value::Map(HashMap::from([
        (
            "helper".to_string(),
            Value::String(format!("{}.kubernetes", crate::PLUGIN)),
        ),
        (
            "files".to_string(),
            Value::Map(HashMap::from([(
                KUBECONFIG_FILE.to_string(),
                Value::String(kubeconfig(&user)),
            )])),
        ),
        (
            "env".to_string(),
            Value::Map(HashMap::from([(
                env,
                Value::String(format!("${{file:{KUBECONFIG_FILE}}}")),
            )])),
        ),
    ])))
}

/// The users-only kubeconfig template. The user's name is a JSON string,
/// which YAML reads as a double-quoted scalar whatever it holds, with each `$`
/// doubled so the presentation template keeps it literal. `${helper:args}`
/// renders as a JSON array, a YAML flow sequence.
fn kubeconfig(user: &str) -> String {
    let name = serde_json::Value::String(user.to_string())
        .to_string()
        .replace('$', "$$");
    format!(
        "apiVersion: v1\n\
         kind: Config\n\
         users:\n\
         - name: {name}\n  \
         user:\n    \
         exec:\n      \
         apiVersion: client.authentication.k8s.io/v1beta1\n      \
         command: ${{helper:command}}\n      \
         args: ${{helper:args}}\n      \
         interactiveMode: Never\n"
    )
}

#[cfg(test)]
mod tests;
