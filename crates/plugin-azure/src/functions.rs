//! `heph.azure.*`: the azure plugin's BUILD functions.
//!
//! `workload` is Azure's federated credential. It is a template presentation
//! that the `auth` plugin renders. It holds only the file and the variables
//! from which the Azure SDKs and CLI read a federated token. It is pure: it
//! reads only its arguments.
//!
//! `blob`, which declares targets, and `blob_auth` are in [`crate::blob`].

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{presentation_ty, pure_fn, req_string};
use hplugin::function::{FnArgs, PluginFnDef};

/// The file `workload` writes the identity token to, under the target's
/// presentation directory.
pub const TOKEN_FILE: &str = "token";

/// What `workload` sets: the token file, and the identity it is federated
/// to (the variables `azidentity`'s `WorkloadIdentityCredential` and the
/// `az` CLI read).
pub const TOKEN_FILE_ENV: &str = "AZURE_FEDERATED_TOKEN_FILE";
pub const CLIENT_ID_ENV: &str = "AZURE_CLIENT_ID";
pub const TENANT_ID_ENV: &str = "AZURE_TENANT_ID";

/// The BUILD functions of the azure plugin, named `plugin` (its configured
/// name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![
        pure_fn(
            plugin,
            "workload",
            vec![
                Param::required("client_id", ParamType::String),
                Param::required("tenant_id", ParamType::String),
            ],
            presentation_ty(),
            "Present an OIDC token as an Azure **federated credential**: a `0600` token file \
         plus `AZURE_FEDERATED_TOKEN_FILE`, `AZURE_CLIENT_ID` and `AZURE_TENANT_ID`. Azure \
         has no generic token-process credential, so this is the only file-shaped door — \
         the SDKs re-read the file on a timer but never re-mint, which is why a build \
         outliving the token needs heph to rotate it.",
            workload,
        ),
        crate::blob::auth_def(plugin),
        crate::blob::blob_def(plugin),
    ]
}

/// `heph.azure.workload(...)`: the token file and the three variables
/// naming it and the identity.
fn workload(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.workload");
    let client_id = req_string(args, &func, "client_id")?;
    let tenant_id = req_string(args, &func, "tenant_id")?;
    let map = |pairs: Vec<(&str, Value)>| {
        Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    };
    Ok(map(vec![
        (
            "files",
            map(vec![(TOKEN_FILE, Value::String("${id_token}".to_string()))]),
        ),
        (
            "env",
            map(vec![
                (
                    TOKEN_FILE_ENV,
                    Value::String(format!("${{file:{TOKEN_FILE}}}")),
                ),
                (CLIENT_ID_ENV, Value::String(client_id)),
                (TENANT_ID_ENV, Value::String(tenant_id)),
            ]),
        ),
    ]))
}

#[cfg(test)]
mod tests;
