//! The k8s plugin's credential presenter: the client-go `ExecCredential`
//! object a kubeconfig `user.exec` reads.
//!
//! A `helper` with `dialect = "kubernetes"` keeps its name (D7): the auth
//! plugin maps the dialect to this presenter, `k8s.kubernetes`, and a
//! workspace that does not configure the `k8s` plugin is refused at parse,
//! naming it.

use hplugin::credential::kit::{accepts, json_line, require, rfc3339};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, PresentRequest, PresenterDecl, Rendered,
    RespondRequest,
};
use std::sync::Arc;

/// This plugin's name: its presenter is the component `k8s.kubernetes`.
pub const PLUGIN: &str = "k8s";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Kubernetes)]
}

/// The material spellings accepted, first present wins.
const KUBERNETES_TOKEN: &[&str] = &["token", "id_token", "value"];

/// The client-go `ExecCredential` object. Unlike the others it renders no
/// document: a kubeconfig is not purely a credential format — it also carries
/// the cluster, which is the author's — so the author templates it and places
/// the callback with `${helper:command}` / `${helper:args}`.
#[derive(Debug)]
pub struct Kubernetes;

impl CredentialPresenter for Kubernetes {
    fn name(&self) -> &str {
        "kubernetes"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: vec![accepts("token", KUBERNETES_TOKEN, true)],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    /// It writes no document of its own, so nothing calls back into heph
    /// unless the presentation's own `files` or `env` place the callback.
    fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        if !req
            .files
            .values()
            .chain(req.env.values())
            .any(|t| t.contains("${helper:command}"))
        {
            anyhow::bail!(
                "a `kubernetes` helper writes no document of its own, so nothing calls back \
                 into heph unless the kubeconfig you present places it — put \
                 `${{helper:command}}` and `${{helper:args}}` in the `exec` stanza of the \
                 user you present"
            );
        }
        Ok(Vec::new())
    }

    fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    /// Pure format: heph knows nothing about Kubernetes beyond this shape and
    /// the kubeconfig stanza that names it. kubectl caches the token until
    /// `expirationTimestamp` and then calls again.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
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
            "apiVersion": "client.authentication.k8s.io/v1beta1",
            "kind": "ExecCredential",
            "status": status,
        });
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
mod tests;
