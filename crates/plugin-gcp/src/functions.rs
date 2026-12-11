//! `heph.gcp.*`: the gcp plugin's BUILD functions (D3).
//!
//! Each expands to the `heph.auth.exec(...)` source an author would write by
//! hand over the gcloud CLI, taken from a tool target the workspace declares
//! (I3: heph runs the declared program, never a host `gcloud`). They hold
//! gcloud's conventions, and nothing else: the argv, the field map, the
//! fallback ttl; and, for `token_env`, the file and variable gcloud and
//! Terraform read an access token from. Pure: they read only their arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, opt_string, presentation_ty, pure_fn, req_string,
};
use hplugin::credential::source::MaterialKind;
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;

/// The CLI's name in its tool, by default.
const BIN: &str = "gcloud";

/// A gcloud access token lives an hour. `config-helper` reports when the one
/// it prints ends; this bounds it only if that report is missing.
pub const ACCESS_TOKEN_TTL: &str = "45m";

/// Where `gcloud config config-helper --format=json` puts the token and its
/// end (an RFC 3339 timestamp): the keys client-go's gcp auth provider read.
const TOKEN_PATH: &str = "credential.access_token";
const EXPIRY_PATH: &str = "credential.token_expiry";

/// The file `token_env` writes the access token to, under the target's
/// presentation directory.
pub const TOKEN_FILE: &str = "access-token";

/// What `token_env` sets: gcloud's `auth/access_token_file` property (every
/// property `<section>/<name>` is also `CLOUDSDK_<SECTION>_<NAME>`), and the
/// variable Terraform's (and OpenTofu's) google provider reads its
/// `access_token` from.
pub const TOKEN_FILE_ENV: &str = "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE";
pub const TOKEN_ENV: &str = "GOOGLE_OAUTH_ACCESS_TOKEN";

/// The BUILD functions of the gcp plugin, named `plugin` (its configured name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![
        access_token_def(plugin),
        pure_fn(
            plugin,
            "token_env",
            vec![],
            presentation_ty(),
            "Present an OAuth access token (kind `bearer`, as `heph.gcp.access_token` yields) \
             the way gcloud and Terraform read one: the token in a 0600 file named by \
             `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` (gcloud's `auth/access_token_file`, so gcloud, \
             and `gke-gcloud-auth-plugin` through it, use the token), and in \
             `GOOGLE_OAUTH_ACCESS_TOKEN` (Terraform's google provider). A snapshot: the \
             token is written once, when the target starts, and is not refreshed while it \
             runs, so a run that outlives the token fails. It is exactly the template \
             presentation written out in docs/CREDENTIALS.md.",
            |_, _| Ok(token_env()),
        ),
    ]
}

/// `heph.gcp.token_env()`: the access token as a file gcloud reads and a
/// variable Terraform reads. A template presentation, so the `auth` plugin
/// renders it and the kind check reads `${token}` off it: a bearer passes, an
/// `id_token` or an `aws` key does not (I14).
///
/// The file is rewritten before the token expires, for as long as the run
/// lasts (refresh ahead, `docs/CREDENTIALS.md`): gcloud re-reads it, so a
/// rollout that outlives the hour-long token keeps working. The variable is
/// a snapshot, handed over once: Terraform's google provider keeps the token
/// it started with.
fn token_env() -> Value {
    let s = |v: String| Value::String(v);
    Value::Map(HashMap::from([
        (
            "files".to_string(),
            Value::Map(HashMap::from([(
                TOKEN_FILE.to_string(),
                s("${token}".to_string()),
            )])),
        ),
        (
            "env".to_string(),
            Value::Map(HashMap::from([
                (TOKEN_ENV.to_string(), s("${token}".to_string())),
                (
                    TOKEN_FILE_ENV.to_string(),
                    s(format!("${{file:{TOKEN_FILE}}}")),
                ),
            ])),
        ),
    ]))
}

fn access_token_def(plugin: &str) -> PluginFnDef {
    pure_fn(
        plugin,
        "access_token",
        with_common(vec![
            Param::required("tool", ParamType::String),
            Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
            Param::optional(
                "ttl",
                ParamType::String,
                Value::String(ACCESS_TOKEN_TTL.to_string()),
            ),
        ]),
        exec_source_ty(),
        "A source over gcloud's own login: runs `<bin> config config-helper --format=json` \
         from the `tool` target and yields kind `bearer`, `token` read from \
         `credential.access_token` and expiring at `credential.token_expiry`. gcloud hands \
         back a cached token until near its end, so the reported expiry, not a fixed age, \
         says when to ask again. `heph auth login` runs `<bin> auth login`. `bin` (default \
         `gcloud`) is the CLI's file name in the tool; `ttl` (default `45m`) bounds a token \
         whose expiry is missing. It is exactly the `heph.auth.exec(...)` written out in \
         docs/CREDENTIALS.md.",
        access_token,
    )
}

fn with_common(mut own: Vec<Param>) -> Vec<Param> {
    own.extend(common_params());
    own
}

fn access_token(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.access_token");
    let tool = req_string(args, &func, "tool")?;
    let bin = req_string(args, &func, "bin")?;
    let ttl = opt_string(args, &func, "ttl")?;
    let source = ExecSource::new([bin.as_str(), "config", "config-helper", "--format=json"])
        .field("token", TOKEN_PATH)
        .expires(EXPIRY_PATH)
        .kind(MaterialKind::Bearer)
        .login([bin.as_str(), "auth", "login"])
        .tool(&tool)
        .ttl(ttl)
        .common(args);
    Ok(source.build())
}

#[cfg(test)]
mod tests;
