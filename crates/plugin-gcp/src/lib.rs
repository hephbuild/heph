//! The gcp plugin: a credential presenter for GCP executable-sourced
//! external-account credentials, and the `gs://` remote cache backend
//! ([`backends`]).
//!
//! `heph.auth.gcp(...)` and a `helper` with `dialect = "gcp"` keep their names
//! (D7): the auth plugin maps the dialect to this presenter, and a workspace
//! that does not configure the `gcp` plugin is refused at parse, naming it.

mod backend;

pub use backend::{ExternalAccountAdc, GCS_ENV_PREFIX, GcsBackend, backends, build};

use hplugin::credential::kit::{
    accepts, decode_config, exact, helper_call, json_line, path_string, require, shell_join,
    strings,
};
use hplugin::credential::{
    CredentialPresenter, PresentRequest, PresenterDecl, Rendered, RespondRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub mod functions;

/// This plugin's name: its presenter is the component `gcp`.
pub const PLUGIN: &str = "gcp";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Gcp)]
}

/// The external-account document this presenter writes.
const GCP_ADC_FILE: &str = "gcp-adc.json";

/// The material spellings accepted, first present wins.
const GCP_TOKEN: &[&str] = &["id_token", "token", "value"];

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation). Unknown keys are ignored.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct GcpConfig {
    audience: Option<String>,
    impersonate: Option<String>,
}

/// GCP executable-sourced external-account credentials.
#[derive(Debug)]
pub struct Gcp;

impl CredentialPresenter for Gcp {
    fn name(&self) -> &str {
        "gcp"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&[
                "GOOGLE_APPLICATION_CREDENTIALS",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
                "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES",
            ]),
            files: strings(&[GCP_ADC_FILE]),
            accepts: vec![accepts("token", GCP_TOKEN, true)],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: GcpConfig = decode_config(PLUGIN, &req.config)?;
        let call = helper_call(req, "gcp")?;
        let mut doc = serde_json::json!({
            "type": "external_account",
            "audience": cfg.audience.unwrap_or_default(),
            "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
            "token_url": "https://sts.googleapis.com/v1/token",
            "credential_source": {
                "executable": {
                    "command": shell_join(&call.command, &call.args),
                    "timeout_millis": 30_000,
                }
            },
        });
        if let Some(sa) = &cfg.impersonate
            && let Some(obj) = doc.as_object_mut()
        {
            obj.insert(
                "service_account_impersonation_url".to_string(),
                serde_json::Value::String(format!(
                    "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{sa}:generateAccessToken"
                )),
            );
        }
        let p = path_string(&req.dir.join(GCP_ADC_FILE));
        Ok(Rendered {
            files: BTreeMap::from([(GCP_ADC_FILE.to_string(), doc.to_string().into_bytes())]),
            env: BTreeMap::from([
                ("GOOGLE_APPLICATION_CREDENTIALS".to_string(), p.clone()),
                ("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE".to_string(), p),
                // No Google SDK will run an executable credential source
                // unless this is set, and forgetting it by hand produces an
                // error from inside the SDK rather than from heph.
                (
                    "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES".to_string(),
                    "1".to_string(),
                ),
            ]),
            ..Rendered::default()
        })
    }

    /// `success` is a field rather than an exit status, and `expiration_time`
    /// is a Unix timestamp. A subject token is a JWT, which is what an OIDC
    /// source yields.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let m = &req.material;
        let token = require(m, GCP_TOKEN, "token")?;
        let mut doc = serde_json::json!({
            "version": 1,
            "success": true,
            "token_type": "urn:ietf:params:oauth:token-type:jwt",
            "id_token": token,
        });
        if let Some(at) = m.expires_at
            && let Some(o) = doc.as_object_mut()
        {
            o.insert("expiration_time".to_string(), serde_json::json!(at));
        }
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
mod tests;
