//! The oci plugin's credential presenter: the Docker credential-helper
//! protocol, `oci.docker`.
//!
//! A credential presents it with `helper = {"presenter": "oci.docker",
//! "registries": [...]}` (or `heph.auth.docker(...)`); the rest of that dict is
//! this presenter's config, which it checks itself. A workspace that does not
//! configure the `oci` plugin is refused at parse, naming the component.

use hplugin::credential::kit::{
    accepts, decode_config, exact, helper_fields, is_write, json_line, no_deferred, path_string,
    require, strings,
};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, HelperFieldType, PresentRequest, PresenterDecl,
    Rendered, RespondRequest, UnmatchedRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Every presenter the oci plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Docker)]
}

/// The executable name Docker resolves `credHelpers: {…: "heph"}` to; the host
/// writes it as a shim that execs the helper argv.
pub const DOCKER_SHIM: &str = "docker-credential-heph";

/// The presenter's config file, under its `docker` subdirectory.
const DOCKER_CONFIG_FILE: &str = "config.json";
/// The subdirectory `DOCKER_CONFIG` names.
const DOCKER_SUBDIR: &str = "docker";

/// The material spellings accepted, first present wins.
const DOCKER_SECRET: &[&str] = &["token", "password", "secret", "value"];
const USERNAME: &[&str] = &["username", "user"];

/// The component name a decode error names.
const COMPONENT: &str = "oci.docker";

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation, minus its `presenter`). An unknown key is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct DockerConfig {
    registries: Vec<String>,
}

/// The Docker credential-helper protocol, via a `docker-credential-heph` shim
/// and a generated `DOCKER_CONFIG` directory.
#[derive(Debug)]
pub struct Docker;

/// A registry as compared: trimmed, one `https://` or `http://` scheme and one
/// trailing `/` stripped, nothing else (T-P). The port is part of it; no IDNA
/// mapping.
fn registry_key(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    s.strip_suffix('/').unwrap_or(s)
}

impl CredentialPresenter for Docker {
    fn name(&self) -> &str {
        "docker"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&["DOCKER_CONFIG"]),
            files: strings(&[DOCKER_CONFIG_FILE]),
            subdir: Some(DOCKER_SUBDIR.to_string()),
            shims: strings(&[DOCKER_SHIM]),
            accepts: vec![
                accepts("secret", DOCKER_SECRET, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            owned_names: strings(&[DOCKER_SUBDIR]),
            helper_fields: helper_fields(&[("registries", HelperFieldType::Strings)]),
            ..PresenterDecl::default()
        }
    }

    /// A credHelpers map with no registry authenticates nothing.
    fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: DockerConfig = decode_config(COMPONENT, &req.config)?;
        no_deferred(COMPONENT, &req.config, &[])?;
        if cfg.registries.is_empty() {
            anyhow::bail!(
                "the docker credential helper needs at least one entry in `registries` — a \
                 credHelpers map with no entries authenticates nothing"
            );
        }
        Ok(Vec::new())
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: DockerConfig = decode_config(COMPONENT, &req.config)?;
        let cred_helpers: serde_json::Map<String, serde_json::Value> = cfg
            .registries
            .iter()
            .map(|r| (r.clone(), serde_json::Value::String("heph".to_string())))
            .collect();
        let doc = serde_json::json!({ "credHelpers": cred_helpers });
        Ok(Rendered {
            files: BTreeMap::from([(DOCKER_CONFIG_FILE.to_string(), doc.to_string().into_bytes())]),
            env: BTreeMap::from([(
                "DOCKER_CONFIG".to_string(),
                path_string(&req.dir.join(DOCKER_SUBDIR)),
            )]),
            // Docker resolves a helper by executable name, so the shim has to
            // exist under that exact name somewhere on PATH.
            shims: vec![DOCKER_SHIM.to_string()],
            ..Rendered::default()
        })
    }

    /// The bare registry URL arrives on stdin; the answer is three keys.
    /// `Username` is the literal `<token>` when the secret is an identity token
    /// rather than a password — that convention is what makes a registry accept
    /// a bearer token through a protocol that only speaks username/password.
    ///
    /// The protocol carries no expiry field, so the tool re-asks only on its
    /// next registry interaction.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        if is_write(req) {
            return Ok(Vec::new());
        }
        let server = req.stdin.trim();
        if let Some(cfg) = &req.config {
            let cfg: DockerConfig = decode_config(COMPONENT, cfg)?;
            let asked = registry_key(server);
            let hit = !asked.is_empty()
                && cfg
                    .registries
                    .iter()
                    .any(|r| registry_key(r).eq_ignore_ascii_case(asked));
            if !hit {
                return Err(UnmatchedRequest {
                    asked: server.to_string(),
                    declared: cfg.registries,
                }
                .into());
            }
        }
        let m = &req.material;
        let secret = require(m, DOCKER_SECRET, "token")?;
        let username = m.field(USERNAME).unwrap_or("<token>");
        let doc = serde_json::json!({
            "ServerURL": server,
            "Username": username,
            "Secret": secret,
        });
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
