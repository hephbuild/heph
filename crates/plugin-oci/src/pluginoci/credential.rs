//! The oci plugin's credential presenter: the Docker credential-helper
//! protocol, `oci.docker`.
//!
//! A credential presents it with `helper = {"presenter": "oci.docker",
//! "registries": [...]}` (or `heph.oci.docker(...)`, the plugin's one BUILD
//! function). The rest of that dict is this presenter's config, which it
//! checks itself. In a workspace that does not configure the `oci` plugin, the
//! credential is refused at parse, and the error names the component.
//!
//! A token-only source (`bearer`) needs the helper's `username`, the name the
//! registry takes the token under. Without it the kind check refuses the
//! source at parse (the presenter's `requires`).

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{self, presentation_ty_with};
use hplugin::credential::kit::{
    accepts, decode_config, exact, helper_fields, is_write, json_line, no_deferred, path_string,
    require, strings,
};
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, ConfigSection, CredentialPresenter, HelperField,
    HelperFieldType, MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered, RespondRequest,
    UnmatchedRequest, helper_dict_ty,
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
        vec![Param::optional(
            "username",
            ParamType::String,
            Value::Null(),
        )],
        presentation_ty_with(helper_dict_ty(COMPONENT, &docker_helper_fields())),
        "Present the credential through the **Docker credential-helper** protocol: \
         heph writes one `DOCKER_CONFIG` directory per target whose `credHelpers` \
         names each registry of each of its `oci.docker` credentials, and prepends \
         the directory holding this credential's `docker-credential-heph-<id>` shim \
         to `PATH`. This is the only presentation that touches `PATH`, because \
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

/// The executable Docker resolves `credHelpers: {…: "heph-<id>"}` to, per
/// credential ([`PresentRequest::credential_shim`]):
/// `docker-credential-heph-<id>`. The host writes it as a shim that execs that
/// credential's helper argv.
pub const DOCKER_SHIM: &str = "docker-credential-heph";
/// What Docker puts before the name of a `credHelpers` entry, for the
/// executable that it runs.
const HELPER_PREFIX: &str = "docker-credential-";

/// The config file, merged across one consumer's `oci.docker` credentials
/// into its `docker` subdirectory.
const DOCKER_CONFIG_FILE: &str = "config.json";
/// The subdirectory `DOCKER_CONFIG` names.
const DOCKER_SUBDIR: &str = "docker";
/// A section's entries: the registry as listed, and the helper it names.
const REGISTRY_ENTRY: &str = "registry";
const HELPER_ENTRY: &str = "helper";

/// The field names accepted in the material. The first one present is used.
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

/// [`DockerConfig`]'s fields, as the declaration types them for a BUILD
/// file, and as `heph.oci.docker`'s return type names them.
fn docker_helper_fields() -> Vec<HelperField> {
    helper_fields(&[
        ("registries", HelperFieldType::Strings),
        ("username", HelperFieldType::String),
    ])
}

/// The Docker credential-helper protocol, via a `docker-credential-heph` shim
/// and a generated `DOCKER_CONFIG` directory.
#[derive(Debug)]
pub struct Docker;

/// A registry as compared: trimmed, with one `https://` or `http://` scheme and
/// one trailing `/` stripped, and nothing else. The port is part of it, and
/// there is no IDNA mapping.
fn registry_key(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    s.strip_suffix('/').unwrap_or(s)
}

/// What two credentials of one consumer are compared by: the registry as
/// compared ([`registry_key`]), lowercased, since a host name is
/// case-insensitive.
fn registry_claim(s: &str) -> String {
    registry_key(s).to_ascii_lowercase()
}

/// The sentence for one registry presented by two credentials, read after
/// "… declares both A and B, and".
fn registry_clash(registry: &str) -> String {
    format!(
        "both present the docker registry `{registry}` — Docker asks one helper per registry, so \
         drop `{registry}` from one of them"
    )
}

fn section_entry<'a>(s: &'a ConfigSection, key: &str) -> anyhow::Result<&'a str> {
    s.entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("a docker config section has no `{key}`"))
}

#[async_trait::async_trait]
impl CredentialPresenter for Docker {
    fn name(&self) -> &str {
        "docker"
    }

    /// No per-credential file: the config is merged across the consumer's
    /// `oci.docker` credentials, because `DOCKER_CONFIG` names one directory.
    /// The shim is per credential, so the merged config can point each
    /// registry at the credential that declared it.
    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&["DOCKER_CONFIG"]),
            subdir: Some(DOCKER_SUBDIR.to_string()),
            config_keys: strings(&[REGISTRY_ENTRY, HELPER_ENTRY]),
            merged_files: strings(&[DOCKER_CONFIG_FILE]),
            credential_shims: strings(&[DOCKER_SHIM]),
            accepts: vec![
                accepts("secret", DOCKER_SECRET, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            owned_names: strings(&[DOCKER_SUBDIR]),
            helper_fields: docker_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    /// The material's own `username` is used first, then the configured one.
    /// Without a configured `username`, the material must carry one. A bare
    /// token is refused at parse (or at acquire, for a source whose yield is
    /// known only then), never answered under an invented name.
    async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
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

    /// A `credHelpers` map with no registry authenticates nothing. Each
    /// registry is claimed. Docker asks one helper per registry, so two
    /// credentials of one consumer that present the same registry are refused,
    /// and the error names both.
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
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
        Ok(cfg
            .registries
            .iter()
            .map(|r| {
                let key = registry_claim(r);
                Claim {
                    clash: registry_clash(&key),
                    label: key.clone(),
                    key,
                }
            })
            .collect())
    }

    /// One section per registry, naming this credential's helper.
    /// [`merge`](Self::merge) writes the config itself.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: DockerConfig = decode_config(COMPONENT, &req.config)?;
        // heph names the shim, and the helper's name comes from it: Docker adds
        // the prefix to the helper's name to find the shim.
        let shim = req.credential_shim(DOCKER_SHIM);
        let Some(helper) = shim.strip_prefix(HELPER_PREFIX) else {
            anyhow::bail!("Docker finds no credential helper called `{shim}`");
        };
        let sections = cfg
            .registries
            .iter()
            .map(|r| ConfigSection {
                claims: vec![registry_claim(r)],
                entries: vec![
                    (REGISTRY_ENTRY.to_string(), r.clone()),
                    (HELPER_ENTRY.to_string(), helper.to_string()),
                ],
            })
            .collect();
        Ok(Rendered {
            sections,
            // Docker resolves a helper by executable name, so this credential's
            // shim has to be on PATH under the exact name that its sections
            // give.
            shims: vec![shim],
            ..Rendered::default()
        })
    }

    /// One config per consumer, because `DOCKER_CONFIG` names one directory. It
    /// holds the registries of every `oci.docker` credential, each pointing at
    /// its own credential's helper.
    ///
    /// A registry that two credentials present is refused, and the error names
    /// both. Docker asks one helper per registry, so it would silently ignore
    /// one of the identities.
    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let mut by_registry: BTreeMap<&str, (&str, &str, &str)> = BTreeMap::new();
        for part in &req.parts {
            for s in &part.sections {
                let Some(claim) = s.claims.first() else {
                    anyhow::bail!(
                        "a docker config section of {} claims no registry",
                        part.credential
                    );
                };
                let entry = (
                    part.credential.as_str(),
                    section_entry(s, REGISTRY_ENTRY)?,
                    section_entry(s, HELPER_ENTRY)?,
                );
                match by_registry.get(claim.as_str()) {
                    Some((other, ..)) if *other != part.credential => {
                        anyhow::bail!("{other} and {} {}", part.credential, registry_clash(claim))
                    }
                    // One credential lists a registry twice: keep the first
                    // spelling.
                    Some(_) => {}
                    None => {
                        by_registry.insert(claim, entry);
                    }
                }
            }
        }
        if by_registry.is_empty() {
            return Ok(Merged::default());
        }
        // In registry order, so the file does not depend on the order of the
        // credentials.
        let cred_helpers: serde_json::Map<String, serde_json::Value> = by_registry
            .values()
            .map(|(_, registry, helper)| {
                (
                    (*registry).to_string(),
                    serde_json::Value::String((*helper).to_string()),
                )
            })
            .collect();
        let doc = serde_json::json!({ "credHelpers": cred_helpers });
        Ok(Merged {
            files: BTreeMap::from([(DOCKER_CONFIG_FILE.to_string(), doc.to_string().into_bytes())]),
            env: BTreeMap::from([("DOCKER_CONFIG".to_string(), path_string(&req.dir))]),
        })
    }

    /// The bare registry URL arrives on stdin, and the answer has three keys.
    /// `Username` is the material's own, else the configured `username`, which
    /// [`requires`](Self::requires) demands for a token-only source. Material
    /// with neither is refused, never answered under an invented name.
    /// The docker CLI's convention for an identity token is
    /// `username = "<token>"`.
    ///
    /// The protocol carries no expiry field, so the tool asks again only on its
    /// next registry interaction.
    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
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
