//! The gcp plugin: a credential presenter for GCP executable-sourced
//! external-account credentials, and the `gs://` remote cache backend
//! ([`cache_backends`]).
//!
//! A credential presents it with `helper = {"presenter": "gcp", ...}`; the
//! rest of that dict is this presenter's config, which it checks itself. A
//! workspace that does not configure the `gcp` plugin is refused at parse,
//! naming the component. (`heph.gcp.workload_identity(...)` is the
//! file-sourced form of the same document, a template presentation that needs
//! no presenter.) Its second presenter, `gcp.adc` ([`adc`]), hands an access
//! token to Application Default Credentials through a token endpoint on the
//! host's per-run listener (`heph.gcp.token_env()`, unless `adc = False`).
//! `heph.gcp.gcs_object(...)` downloads one object ([`gcs_object`]).

pub mod adc;
mod backend;
mod gcs_object;

pub use adc::GcpAdc;
pub use backend::{GCS_ENV_PREFIX, GcsBackend, build, cache_backends};

use hplugin::credential::kit::{
    accepts, decode_config, exact, helper_call, helper_fields, json_line, no_deferred, path_string,
    require, shell_join, strings,
};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, EnvClaim, HelperFieldType, PresentRequest,
    PresenterDecl, Rendered, RespondRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;

pub mod functions;

/// This plugin's name: its presenter is the component `gcp`.
pub const PLUGIN: &str = "gcp";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Gcp), Arc::new(GcpAdc)]
}

/// The external-account document this presenter writes.
const GCP_ADC_FILE: &str = "gcp-adc.json";

/// The material spellings accepted, first present wins.
const GCP_TOKEN: &[&str] = &["id_token", "token", "value"];

/// Variables that pick the project, region or zone a Google tool works on.
/// They select content and are not credential material, so no presenter may
/// present one and a consumer sets them as ordinary hashed inputs.
const GCP_CONTENT_SELECTORS: &[&str] = &[
    "CLOUDSDK_CORE_PROJECT",
    "CLOUDSDK_COMPUTE_REGION",
    "CLOUDSDK_COMPUTE_ZONE",
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
];

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation, minus its `presenter`). An unknown key is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct GcpConfig {
    audience: Option<String>,
    impersonate: Option<String>,
}

/// The variables that name a process's one application default credential.
const GCP_ADC_ENV: &[&str] = &[
    "GOOGLE_APPLICATION_CREDENTIALS",
    "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
];

/// The claim every presentation of an application default credential
/// makes, the external-account document's and the token endpoint's
/// ([`GcpAdc`]) alike: a process has one, so two credentials of one consumer
/// cannot both be it, and there is nothing to merge them into.
fn adc_claim() -> Claim {
    Claim {
        key: "adc".to_string(),
        label: "the Google application default credential".to_string(),
        clash: "both present the Google application default credential \
                (GOOGLE_APPLICATION_CREDENTIALS), and a process has one — split the target, or \
                drop one of them"
            .to_string(),
    }
}

/// GCP executable-sourced external-account credentials.
#[derive(Debug)]
pub struct Gcp;

#[async_trait::async_trait]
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
            content_selectors: strings(GCP_CONTENT_SELECTORS),
            // A template presentation naming the ADC document itself
            // (`heph.gcp.workload_identity`) is the same one credential.
            env_claim: Some(EnvClaim {
                names: strings(GCP_ADC_ENV),
                claim: Some(adc_claim()),
                why: "it names the process's one application default credential, which the \
                      `gcp` helper's document is too"
                    .to_string(),
            }),
            helper_fields: helper_fields(&[
                ("audience", HelperFieldType::String),
                ("impersonate", HelperFieldType::String),
            ]),
            ..PresenterDecl::default()
        }
    }

    /// The document names the pool provider the token is presented for, so
    /// a presentation without one cannot be rendered. It claims the
    /// application default credential ([`adc_claim`]).
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: GcpConfig = decode_config(PLUGIN, &req.config)?;
        no_deferred(PLUGIN, &req.config, &[])?;
        if cfg.audience.is_none() {
            anyhow::bail!(
                "the gcp credential helper needs an `audience` — the workload-identity pool \
                 provider this token is presented for"
            );
        }
        Ok(vec![adc_claim()])
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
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
    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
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
mod linked_tests;
#[cfg(test)]
mod tests;
