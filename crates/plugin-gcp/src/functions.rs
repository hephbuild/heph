//! `heph.gcp.*`: the gcp plugin's BUILD functions (D3).
//!
//! Each expands to the `heph.auth.exec(...)` source an author would write by
//! hand over the gcloud CLI, taken from a tool target the workspace declares
//! (I3: heph runs the declared program, never a host `gcloud`). They hold
//! gcloud's conventions, and nothing else: the argv, the field map, the
//! fallback ttl. Pure: they read only their arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, opt_string, pure_fn, req_string,
};
use hplugin::credential::source::MaterialKind;
use hplugin::function::{FnArgs, PluginFnDef};

/// The CLI's name in its tool, by default.
const BIN: &str = "gcloud";

/// A gcloud access token lives an hour. `config-helper` reports when the one
/// it prints ends; this bounds it only if that report is missing.
pub const ACCESS_TOKEN_TTL: &str = "45m";

/// Where `gcloud config config-helper --format=json` puts the token and its
/// end (an RFC 3339 timestamp): the keys client-go's gcp auth provider read.
const TOKEN_PATH: &str = "credential.access_token";
const EXPIRY_PATH: &str = "credential.token_expiry";

/// The BUILD functions of the gcp plugin, named `plugin` (its configured name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![pure_fn(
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
    )]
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
