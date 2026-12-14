//! The oci plugin's credential presenter: the Docker credential-helper
//! protocol, `oci.docker`.
//!
//! A credential presents it with `helper = {"presenter": "oci.docker",
//! "registries": [...]}` (or `heph.oci.docker(...)`, the plugin's one BUILD
//! function); the rest of that dict is this presenter's config, which it
//! checks itself. A workspace that does not configure the `oci` plugin is
//! refused at parse, naming the component.
//!
//! A token-only source (`bearer`) needs the helper's `username`, the name the
//! registry takes the token under: without it the kind check refuses the
//! source at parse (the presenter's `requires`).

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{self, presentation_ty};
use hplugin::credential::kit::{
    accepts, decode_config, exact, helper_fields, is_write, json_line, no_deferred, path_string,
    require, strings,
};
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, CredentialPresenter, HelperFieldType, PresentRequest,
    PresenterDecl, Rendered, RespondRequest, UnmatchedRequest,
};
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

/// Every presenter the oci plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Docker)]
}

/// The oci plugin's BUILD functions, named `plugin` (its configured name):
/// `heph.oci.docker`. Pure: it reads only its arguments.
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![declare::pure_fn_positional(
        plugin,
        "docker",
        vec![Param::required("registries", declare::strs())],
        vec![Param::optional("username", ParamType::String, Value::Null())],
        presentation_ty(),
        "Present the credential through the **Docker credential-helper** protocol: \
         heph writes a `DOCKER_CONFIG` directory whose `credHelpers` names each \
         registry, and prepends the directory holding a `docker-credential-heph` \
         shim to `PATH`. This is the only presentation that touches `PATH`, because \
         Docker resolves a helper by executable name. `username` is the name a \
         token-only credential is answered under, the registry's own convention \
         (`oauth2accesstoken` for Artifact Registry, `x-access-token` for ghcr.io, \
         `AWS` for ECR); the material's own username wins. Without it the material \
         must hold one, and a token-only source is refused at parse.",
        docker,
    )]
}

/// `heph.oci.docker(registries, username = None)`: the `oci.docker` helper
/// for `registries`. `username` is set only when passed, so a declaration
/// without it keeps its resolution key.
fn docker(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.docker");
    let registries = declare::positional_strings(args, &func, "`registries`")?;
    let mut helper = HashMap::from([
        (
            "presenter".to_string(),
            Value::String(COMPONENT.to_string()),
        ),
        (
            "registries".to_string(),
            Value::List(registries.into_iter().map(Value::String).collect()),
        ),
    ]);
    if let Some(username) = declare::opt_string(args, &func, "username")? {
        helper.insert("username".to_string(), Value::String(username));
    }
    Ok(Value::Map(HashMap::from([(
        "helper".to_string(),
        Value::Map(helper),
    )])))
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
    /// The `Username` answered for material that holds a token but no
    /// username of its own. A registry takes a bearer token as the password
    /// of basic auth under a username of its own convention
    /// (`oauth2accesstoken` for Artifact Registry, `AWS` for ECR, any name
    /// for ghcr.io), which no token source knows.
    username: Option<String>,
}

/// The `requires` hint for material with no username: what to set instead.
const USERNAME_HINT: &str = "A registry takes a token as the password of basic auth, under a \
     username of its own convention: pass it as `username = \"…\"` to `heph.oci.docker` (the \
     helper's `username`), e.g. `oauth2accesstoken` for Artifact Registry, `x-access-token` for \
     ghcr.io, `AWS` for ECR";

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
            helper_fields: helper_fields(&[
                ("registries", HelperFieldType::Strings),
                ("username", HelperFieldType::String),
            ]),
            ..PresenterDecl::default()
        }
    }

    /// The material's own `username` wins; a configured `username` stands in
    /// for one the material lacks. Without it, the material must carry one:
    /// a bare token is refused at parse (or at acquire, for a source whose
    /// yield is known only then), never answered under a made-up name.
    fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let cfg: DockerConfig = decode_config(COMPONENT, config)?;
        let username = accepts("username", USERNAME, cfg.username.is_none());
        Ok(vec![
            accepts("secret", DOCKER_SECRET, true),
            if cfg.username.is_none() {
                username.with_hint(USERNAME_HINT)
            } else {
                username
            },
        ])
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
        if cfg.username.as_deref().is_some_and(|u| u.trim().is_empty()) {
            anyhow::bail!(
                "the docker credential helper's `username` is empty — a registry refuses basic \
                 auth without one; leave it unset to use the material's own"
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
    /// `Username` is the material's own, else the configured `username`
    /// (which [`requires`](Self::requires) holds a token-only source to);
    /// material with neither is refused, never answered under a made-up name.
    /// The docker CLI's identity-token convention is `username = "<token>"`.
    ///
    /// The protocol carries no expiry field, so the tool re-asks only on its
    /// next registry interaction.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        if is_write(req) {
            return Ok(Vec::new());
        }
        let server = req.stdin.trim();
        let mut configured = None;
        if let Some(cfg) = &req.config {
            let cfg: DockerConfig = decode_config(COMPONENT, cfg)?;
            configured = cfg.username;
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
        let Some(username) = m.field(USERNAME).or(configured.as_deref()) else {
            anyhow::bail!("the credential's material has a token but no username. {USERNAME_HINT}");
        };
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
