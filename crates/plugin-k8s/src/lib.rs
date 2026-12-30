//! The k8s plugin's credential presenter: the client-go `ExecCredential`
//! object a kubeconfig `user.exec` reads.
//!
//! A credential presents it with `helper = {"presenter": "k8s.kubernetes",
//! "user": "<name>"}` (or `heph.k8s.exec_credential(user)`): heph writes one
//! users-only kubeconfig per target, merged across its `k8s.kubernetes`
//! credentials, each user's `exec` calling back for its own credential, and
//! points `KUBECONFIG` at it. A helper naming no `user` writes nothing: the
//! author templates the kubeconfig and places the callback. A workspace that
//! does not configure the `k8s` plugin is refused at parse, naming the
//! component.

use anyhow::Context as _;
use hplugin::credential::kit::{
    accepts, exact, helper_call, helper_fields, json_line, no_deferred, path_string, require,
    rfc3339, strings,
};
use hplugin::credential::{
    CheckRequest, Claim, ConfigSection, CredentialPresenter, HelperFieldType, MergeRequest, Merged,
    PresentRequest, PresenterDecl, Rendered, RespondRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub mod functions;

/// This plugin's name: its presenter is the component `k8s.kubernetes`.
pub const PLUGIN: &str = "k8s";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Kubernetes)]
}

/// The component name a message names.
const COMPONENT: &str = "k8s.kubernetes";

/// The one setting `config_user` reads, as the declaration types it for a
/// BUILD file, and as `heph.k8s.exec_credential`'s return type names it.
fn kubernetes_helper_fields() -> Vec<hplugin::credential::HelperField> {
    helper_fields(&[(USER_KEY, HelperFieldType::String)])
}

/// The material spellings accepted, first present wins.
const KUBERNETES_TOKEN: &[&str] = &["token", "id_token", "value"];

/// The helper config key naming the kubeconfig user: the only one read.
const USER_KEY: &str = "user";

/// The kubeconfig merged across one consumer's `k8s.kubernetes` credentials
/// that name a `user`, in [`SUBDIR`] of the consumer's directory.
pub const KUBECONFIG_FILE: &str = "kubeconfig";
/// The subdirectory the merged kubeconfig goes into.
const SUBDIR: &str = "kubernetes";
/// The variable naming the merged kubeconfig.
const KUBECONFIG_ENV: &str = "KUBECONFIG";

/// A section's entries: the user's name, and the callback argv its `exec`
/// runs (`args` a JSON array).
const USER_ENTRY: &str = "user";
const COMMAND_ENTRY: &str = "command";
const ARGS_ENTRY: &str = "args";

/// The client-go exec credential API both the kubeconfig's `exec` and the
/// helper's answer name.
const EXEC_API_VERSION: &str = "client.authentication.k8s.io/v1beta1";

/// The client-go `ExecCredential` object, through a users-only kubeconfig heph
/// writes when the helper names a `user`. A kubeconfig is not purely a
/// credential format — it also carries the cluster, which is the author's —
/// so heph writes only the `users` half and the consumer lists the cluster's
/// file after it in `KUBECONFIG`. Without a `user`, the author templates the
/// kubeconfig and places the callback with `${helper:command}` /
/// `${helper:args}`.
#[derive(Debug)]
pub struct Kubernetes;

/// The kubeconfig user a helper's config names, if any. `user` is the only
/// key read: any other is a typo or meant for another presenter.
fn config_user(config: &serde_json::Value) -> anyhow::Result<Option<&str>> {
    let map = match config {
        serde_json::Value::Null => return Ok(None),
        serde_json::Value::Object(map) => map,
        _ => anyhow::bail!("presenter `{COMPONENT}` takes a dict config"),
    };
    if let Some(key) = map.keys().find(|k| k.as_str() != USER_KEY) {
        anyhow::bail!(
            "presenter `{COMPONENT}` reads only `{USER_KEY}`, but the helper names `{key}`"
        );
    }
    match map.get(USER_KEY) {
        None => Ok(None),
        Some(serde_json::Value::String(u)) if u.is_empty() => {
            anyhow::bail!("presenter `{COMPONENT}`: `{USER_KEY}` must not be empty")
        }
        Some(serde_json::Value::String(u)) => Ok(Some(u)),
        Some(_) => anyhow::bail!("presenter `{COMPONENT}`: `{USER_KEY}` must be a string"),
    }
}

/// The sentence for one user presented by two credentials, read after
/// "… declares both A and B, and".
fn user_clash(user: &str) -> String {
    format!(
        "both present the kubeconfig user `{user}` — kubectl takes the first file's user of a \
         name, so one identity would silently lose: give one of them another `{USER_KEY}`"
    )
}

fn section_entry<'a>(s: &'a ConfigSection, key: &str) -> anyhow::Result<&'a str> {
    s.entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("a kubeconfig section has no `{key}`"))
}

#[async_trait::async_trait]
impl CredentialPresenter for Kubernetes {
    fn name(&self) -> &str {
        "kubernetes"
    }

    /// No per-credential file: the kubeconfig is merged across the
    /// consumer's `k8s.kubernetes` credentials, because kubectl takes the
    /// first `KUBECONFIG` entry's user of a name, and two presentations
    /// setting `KUBECONFIG` would collide. Each user's `exec` names its own
    /// credential's argv, so no shim is needed.
    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&[KUBECONFIG_ENV]),
            subdir: Some(SUBDIR.to_string()),
            config_keys: strings(&[USER_ENTRY, COMMAND_ENTRY, ARGS_ENTRY]),
            merged_files: strings(&[KUBECONFIG_FILE]),
            accepts: vec![accepts("token", KUBERNETES_TOKEN, true)],
            responds: true,
            owned_names: strings(&[SUBDIR]),
            // The cluster's context names one user: a source presenting
            // another would reach no identity on the machine it wins on.
            uniform_claims: true,
            helper_fields: kubernetes_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    /// With a `user`, the user is claimed: two credentials of one consumer
    /// presenting one user are refused, naming both. Without one, nothing
    /// calls back into heph unless the presentation's own `files` or `env`
    /// place the callback.
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let user = config_user(&req.config)?;
        no_deferred(COMPONENT, &req.config, &[])?;
        if let Some(user) = user {
            return Ok(vec![Claim {
                key: user.to_string(),
                label: user.to_string(),
                clash: user_clash(user),
            }]);
        }
        if !req
            .files
            .values()
            .chain(req.env.values())
            .any(|t| t.contains("${helper:command}"))
        {
            anyhow::bail!(
                "a `kubernetes` helper with no `user` writes no document of its own, so nothing \
                 calls back into heph unless the kubeconfig you present places it — name the \
                 kubeconfig user (`heph.k8s.exec_credential(user = …)`), or put \
                 `${{helper:command}}` and `${{helper:args}}` in the `exec` stanza of the user \
                 you present"
            );
        }
        Ok(Vec::new())
    }

    /// With a `user`, one section naming it and this credential's callback
    /// argv; the kubeconfig itself is the merge's. Without one, nothing.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let Some(user) = config_user(&req.config)? else {
            return Ok(Rendered::default());
        };
        let call = helper_call(req, COMPONENT)?;
        let args = serde_json::to_string(&call.args).context("encode the helper argv")?;
        Ok(Rendered {
            sections: vec![ConfigSection {
                claims: vec![user.to_string()],
                entries: vec![
                    (USER_ENTRY.to_string(), user.to_string()),
                    (COMMAND_ENTRY.to_string(), path_string(&call.command)),
                    (ARGS_ENTRY.to_string(), args),
                ],
            }],
            ..Rendered::default()
        })
    }

    /// One users-only kubeconfig per consumer, because `KUBECONFIG` is set
    /// once: every `k8s.kubernetes` credential's user, in user order, each
    /// `exec` calling back for its own credential, and `KUBECONFIG` naming
    /// it. Written as JSON, which kubectl reads as YAML: every name and
    /// argument is a quoted string, whatever it holds.
    ///
    /// A user two credentials present is refused, naming both: kubectl takes
    /// the first definition of a name, so one identity would silently lose.
    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let mut by_user: BTreeMap<&str, (&str, &str, Vec<String>)> = BTreeMap::new();
        for part in &req.parts {
            for s in &part.sections {
                let user = section_entry(s, USER_ENTRY)?;
                let command = section_entry(s, COMMAND_ENTRY)?;
                let args: Vec<String> = serde_json::from_str(section_entry(s, ARGS_ENTRY)?)
                    .with_context(|| {
                        format!("decode the helper argv of {}'s section", part.credential)
                    })?;
                match by_user.get(user) {
                    Some((other, ..)) if *other != part.credential => {
                        anyhow::bail!("{other} and {} {}", part.credential, user_clash(user))
                    }
                    Some(_) => {}
                    None => {
                        by_user.insert(user, (part.credential.as_str(), command, args));
                    }
                }
            }
        }
        if by_user.is_empty() {
            return Ok(Merged::default());
        }
        let users: Vec<serde_json::Value> = by_user
            .iter()
            .map(|(user, (_, command, args))| {
                serde_json::json!({
                    "name": user,
                    "user": {"exec": {
                        "apiVersion": EXEC_API_VERSION,
                        "command": command,
                        "args": args,
                        "interactiveMode": "Never",
                    }},
                })
            })
            .collect();
        let doc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "users": users,
        });
        let mut body = serde_json::to_vec_pretty(&doc).context("encode the kubeconfig")?;
        body.push(b'\n');
        Ok(Merged {
            files: BTreeMap::from([(KUBECONFIG_FILE.to_string(), body)]),
            env: BTreeMap::from([(
                KUBECONFIG_ENV.to_string(),
                path_string(&req.dir.join(KUBECONFIG_FILE)),
            )]),
        })
    }

    /// Pure format: heph knows nothing about Kubernetes beyond this shape and
    /// the kubeconfig stanza that names it. kubectl caches the token until
    /// `expirationTimestamp` and then calls again.
    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let m = &req.material;
        let token = require(m, KUBERNETES_TOKEN, "token")?;
        let mut status = serde_json::json!({ "token": token });
        if let Some(at) = m.expires_at.and_then(rfc3339)
            && let Some(o) = status.as_object_mut()
        {
            o.insert(
                "expirationTimestamp".to_string(),
                serde_json::Value::String(at),
            );
        }
        let doc = serde_json::json!({
            "apiVersion": EXEC_API_VERSION,
            "kind": "ExecCredential",
            "status": status,
        });
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
mod linked_tests;
#[cfg(test)]
mod tests;
