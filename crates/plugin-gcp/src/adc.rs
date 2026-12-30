//! `gcp.adc`: an access token handed to Application Default Credentials
//! through a token endpoint on the host's per-run listener, on 127.0.0.1.
//!
//! Application Default Credentials (ADC), in every Google client library,
//! Terraform's google provider and `gke-gcloud-auth-plugin
//! --use_application_default_credentials`, look for a credential in this
//! order, and take the first they find:
//!
//! 1. the file `GOOGLE_APPLICATION_CREDENTIALS` names;
//! 2. the well-known file, `application_default_credentials.json` under
//!    gcloud's config directory, found through the passwd entry's home when
//!    `HOME` is unset (Go's `user.Current()`, Python's `expanduser`, Java's
//!    `user.home`), so leaving `HOME` unset does not hide it;
//! 3. the GCE metadata server.
//!
//! No ADC file type holds a bare access token, so this presenter puts heph
//! first in that chain: it presents `GOOGLE_APPLICATION_CREDENTIALS` naming
//! an `external_account_authorized_user` document whose `token_url` is the
//! listener's `/token`. A library refreshes it by POSTing its
//! `refresh_token`, which is the listener's per-run secret
//! ([`ListenerHandle::secret`]); the answer is the current access token. A
//! developer's own well-known file, or a `GOOGLE_APPLICATION_CREDENTIALS`
//! inherited from a runner or `pass_env`, can therefore no longer outrank
//! the declared credential: the first is never reached, and the second, set
//! by a target, `pass_env` or `runtime_pass_env`, clashes with the presented
//! variable, loudly (a runner's declared environment is overridden in heph's
//! favour; a runner whose own program re-sets it after heph's handoff, such
//! as `nix develop`, `devenv shell` or a container's entrypoint, is outside
//! what heph sees). Terraform's own variables, read before ADC, are
//! presented empty for the same reason ([`TERRAFORM_ENV`]). Go (`golang.org/x/oauth2`
//! v0.13.0 on, and `cloud.google.com/go/auth`), Python's `google-auth`,
//! Java's and Node's `google-auth-library` all accept a plain-http loopback
//! `token_url` (docs/plugins/gcp.md has the table).
//!
//! The listener answers that one endpoint and nothing else: every other
//! path is a 404. A client that only knows the GCE metadata server is not
//! served. Neither is the project id, which selects which project's data a
//! tool reads, so it is an ordinary hashed input on the consumer
//! (`GOOGLE_CLOUD_PROJECT`, `CLOUDSDK_CORE_PROJECT`), never part of a
//! presentation (E7).
//!
//! `heph.gcp.token_env()` presents through it unless given `adc = False`; a
//! hand-written `helper = {"presenter": "gcp.adc"}` takes no setting.
//!
//! Who can read the token: the endpoint answers only a request carrying the
//! secret, which only the presented 0600 file holds, and it judges that in
//! `admit`, before the host fetches the token: a request without it makes
//! the run refresh nothing. The target, and
//! anything it runs, can read that file, and so can another process of the
//! same user; a process that cannot read it cannot get the token. A web
//! page cannot either: the host refuses a request whose `Host` is not the
//! listener's own address, which is what a page that rebinds its own name to
//! 127.0.0.1 sends.

use crate::{PLUGIN, adc_claim};
use hplugin::credential::kit::{accepts, decode_config, exact, path_string, require, strings};
use hplugin::credential::{
    Admission, CheckRequest, Claim, CredentialPresenter, ListenerDecl, ListenerHandle, Material,
    PresentRequest, PresenterDecl, Rendered, ServeRequest, ServeResponse,
};
use std::collections::BTreeMap;

/// The presenter's local name: the component is `gcp.adc`.
pub const NAME: &str = "adc";

/// The remedy the host's warning names when a consumer runs through a
/// runner, which may not reach the listener: `token_env`'s opt-out, which
/// serves nothing.
pub const UNREACHABLE_HINT: &str = "present the token with `token_env(adc = False)`, which \
     serves nothing (gcloud's token file and `GOOGLE_OAUTH_ACCESS_TOKEN`), or run the \
     container on the host's network (`--network=host`, Linux only)";

/// The first place ADC looks.
pub const ADC_ENV: &str = "GOOGLE_APPLICATION_CREDENTIALS";
/// The authorized-user document it names.
pub const ADC_FILE: &str = "gcp-adc-endpoint.json";
/// What Terraform's google provider reads before ADC: a credential document
/// (the first three) or a bare access token, which never renews. Presented
/// empty, which the provider takes as unset (`envvar.MultiEnvSearch`), so
/// it falls to ADC and to heph; and so a value inherited through a target's
/// `env`, `pass_env`, `runtime_pass_env` or a producer's `transitive` env
/// clashes with the presented one, loudly, rather than outranking it.
/// `GOOGLE_IMPERSONATE_SERVICE_ACCOUNT` is not here: impersonating another
/// account on top of the presented identity is the consumer's own choice.
pub const TERRAFORM_ENV: &[&str] = &[
    "GOOGLE_CREDENTIALS",
    "GOOGLE_CLOUD_KEYFILE_JSON",
    "GCLOUD_KEYFILE_JSON",
    "GOOGLE_OAUTH_ACCESS_TOKEN",
];
/// Where that document's refresh goes: the one path the listener answers.
pub const TOKEN_PATH: &str = "/token";
/// The document's client id and secret: every library requires both to be
/// non-empty, and sends them as HTTP Basic auth. Not a secret: the
/// `refresh_token` is.
const CLIENT_ID: &str = "heph";
const CLIENT_SECRET: &str = "heph-listener";

/// How long a client is told a token with no reported expiry lives: it asks
/// again after this, and the host answers from the chain.
const NO_EXPIRY_SECS: u64 = 300;

/// The material field read: a `bearer` token, as `heph.gcp.access_token`
/// yields.
const TOKEN: &[&str] = &["token"];

/// What the presentation configures: nothing. An unknown key is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct AdcConfig {}

/// An access token served to ADC through a per-run token endpoint.
#[derive(Debug)]
pub struct GcpAdc;

#[async_trait::async_trait]
impl CredentialPresenter for GcpAdc {
    fn name(&self) -> &str {
        NAME
    }

    fn declaration(&self) -> PresenterDecl {
        let mut env = exact(&[ADC_ENV]);
        env.extend(exact(TERRAFORM_ENV));
        PresenterDecl {
            env,
            files: strings(&[ADC_FILE]),
            accepts: vec![accepts("token", TOKEN, true)],
            listener: Some(ListenerDecl {
                // No header is read: the secret in the form is the check.
                headers: Vec::new(),
                // The token endpoint's form.
                body: true,
                unreachable_hint: UNREACHABLE_HINT.to_string(),
            }),
            ..PresenterDecl::default()
        }
    }

    /// A process has one application default credential, and the presented
    /// document is one: it claims it ([`adc_claim`]).
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        decode_config::<AdcConfig>(PLUGIN, &req.config)?;
        Ok(vec![adc_claim()])
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        decode_config::<AdcConfig>(PLUGIN, &req.config)?;
        let Some(listener) = &req.listener else {
            anyhow::bail!(
                "gcp.adc: the host opened no listener for credential {}: this heph does not \
                 serve a presenter's listener, upgrade heph",
                req.credential
            );
        };
        let mut env = BTreeMap::from([(ADC_ENV.to_string(), path_string(&req.dir.join(ADC_FILE)))]);
        env.extend(TERRAFORM_ENV.iter().map(|n| (n.to_string(), String::new())));
        Ok(Rendered {
            files: BTreeMap::from([(ADC_FILE.to_string(), adc_document(listener))]),
            env,
            ..Rendered::default()
        })
    }

    /// Everything but a refresh-token grant to `/token` carrying the
    /// listener's secret is refused here, before the host fetches the token,
    /// so a guess makes the run refresh nothing.
    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        Ok(judge(req).map_or(Admission::Admit, Admission::Refuse))
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Ok(answer(req, now))
    }
}

/// The `external_account_authorized_user` document ADC reads: its refresh
/// goes to the listener's token endpoint with the listener's secret.
fn adc_document(listener: &ListenerHandle) -> Vec<u8> {
    serde_json::json!({
        "type": "external_account_authorized_user",
        "client_id": CLIENT_ID,
        "client_secret": CLIENT_SECRET,
        "refresh_token": listener.secret,
        "token_url": format!("http://{}{TOKEN_PATH}", listener.address),
    })
    .to_string()
    .into_bytes()
}

/// The response to `req` at `now` (Unix seconds): the current access token
/// for a request [`judge`] admits, its refusal otherwise. `serve` judges
/// again, though the host calls it only for an admitted request: the token
/// is never in an answer the judgement did not allow.
fn answer(req: &ServeRequest, now: u64) -> ServeResponse {
    judge(req).unwrap_or_else(|| token(req, now))
}

/// The refusal of `req`, or `None` for the one request answered: the token
/// endpoint the presented ADC document names, a POST of a refresh-token
/// grant whose `refresh_token` is the listener's secret, which only that
/// document holds. Every other path is a 404. Reads no material.
fn judge(req: &ServeRequest) -> Option<ServeResponse> {
    if req.path != TOKEN_PATH {
        return Some(text(
            404,
            &format!(
                "{}: not served: heph answers only POST {TOKEN_PATH}\n",
                req.path
            ),
        ));
    }
    if req.method != "POST" {
        return Some(oauth_error(
            405,
            "invalid_request",
            "the token endpoint takes a POST",
        ));
    }
    let mut grant = None;
    let mut presented = None;
    for (k, v) in url::form_urlencoded::parse(&req.body) {
        match k.as_ref() {
            "grant_type" => grant = Some(v),
            "refresh_token" => presented = Some(v),
            _ => {}
        }
    }
    if grant.as_deref() != Some("refresh_token") {
        return Some(oauth_error(
            400,
            "unsupported_grant_type",
            "only grant_type=refresh_token is answered",
        ));
    }
    if req.secret.is_empty()
        || !presented.is_some_and(|p| same(p.as_bytes(), req.secret.as_bytes()))
    {
        return Some(oauth_error(
            401,
            "invalid_grant",
            "the refresh_token is not the one heph presented to this run",
        ));
    }
    None
}

/// `a == b`, in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// An OAuth 2 error document (RFC 6749 §5.2), which the libraries print.
fn oauth_error(status: u16, error: &str, description: &str) -> ServeResponse {
    json(
        status,
        &serde_json::json!({"error": error, "error_description": description}),
    )
}

/// The token document, or a 503 saying why there is none.
fn token(req: &ServeRequest, now: u64) -> ServeResponse {
    let Some(m) = &req.material else {
        let why = req.material_error.as_deref().unwrap_or("no material");
        return text(
            503,
            &format!("heph could not get the access token: {why}\n"),
        );
    };
    match require(m, TOKEN, "token") {
        Ok(token) => json(
            200,
            &serde_json::json!({
                "access_token": token,
                "expires_in": expires_in(m, now),
                "token_type": "Bearer",
            }),
        ),
        Err(e) => text(
            503,
            &format!("heph could not get the access token: {e:#}\n"),
        ),
    }
}

/// Seconds until `m` expires, at least 1: a library refuses a token whose
/// `expires_in` is 0. [`NO_EXPIRY_SECS`] when it reports none.
fn expires_in(m: &Material, now: u64) -> u64 {
    m.expires_at
        .map_or(NO_EXPIRY_SECS, |at| at.saturating_sub(now).max(1))
}

fn respond(status: u16, content_type: &str, body: Vec<u8>) -> ServeResponse {
    ServeResponse {
        status,
        headers: vec![("Content-Type".to_string(), content_type.to_string())],
        body,
    }
}

fn text(status: u16, body: &str) -> ServeResponse {
    respond(status, "text/plain", body.as_bytes().to_vec())
}

fn json(status: u16, doc: &serde_json::Value) -> ServeResponse {
    respond(status, "application/json", doc.to_string().into_bytes())
}

#[cfg(test)]
#[path = "adc_tests.rs"]
mod tests;
