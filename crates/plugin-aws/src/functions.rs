//! `heph.aws.*`: the aws plugin's BUILD functions (D3).
//!
//! Each expands to the `heph.auth.exec(...)` source an author would write by
//! hand over the AWS CLI, taken from a tool target the workspace declares
//! (I3: heph runs the declared program, never a host `aws`). They hold
//! AWS's conventions, and nothing else: the argv, the field names, ECR's
//! `AWS` username. Pure: they read only their arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, opt_string, pure_fn, req_string,
};
use hplugin::credential::source::MaterialKind;
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;

/// The CLI's name in its tool, by default.
const BIN: &str = "aws";

/// ECR's authorization token lives 12 hours and the CLI reports no expiry:
/// re-acquire an hour before it ends.
pub const ECR_TTL: &str = "11h";

/// The BUILD functions of the aws plugin, named `plugin` (its configured name).
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![
        pure_fn(
            plugin,
            "sso_profile",
            with_common(vec![
                Param::required("profile", ParamType::String),
                Param::required("tool", ParamType::String),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ]),
            exec_source_ty(),
            "A source over an AWS SSO (IAM Identity Center) profile: runs `<bin> configure \
             export-credentials --profile <profile> --format process` from the `tool` target \
             and yields kind `aws` (`access_key_id`, `secret_access_key`, `session_token`, \
             expiring at `Expiration`). `heph auth login` runs `<bin> sso login --profile \
             <profile>`. Presented by default as `heph.auth.aws_process(profile = <profile>)`; \
             `present` replaces that. `bin` (default `aws`) is the CLI's file name in the tool; \
             `ttl` bounds material that reports no expiry. It is exactly the \
             `heph.auth.exec(...)` written out in docs/CREDENTIALS.md.",
            sso_profile,
        ),
        pure_fn(
            plugin,
            "ecr_login",
            with_common(vec![
                Param::required("tool", ParamType::String),
                Param::optional("registry", ParamType::String, Value::Null()),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::String(ECR_TTL.to_string())),
            ]),
            exec_source_ty(),
            "A source over Amazon ECR's registry password: runs `<bin> ecr get-login-password` \
             from the `tool` target and yields kind `basic`, username the literal `AWS` and \
             password the CLI's output. With `registry` \
             (`<account>.dkr.ecr.<region>.amazonaws.com`), it passes `--region <region>`. \
             Give the AWS identity it runs as with `credentials = [<aws credential>]`, and \
             present it with `heph.auth.docker([...])` on the credential. `ttl` (default `11h`) \
             re-acquires before the 12-hour token ends. It is exactly the \
             `heph.auth.exec(...)` written out in docs/CREDENTIALS.md.",
            ecr_login,
        ),
    ]
}

fn with_common(mut own: Vec<Param>) -> Vec<Param> {
    own.extend(common_params());
    own
}

fn display(plugin: &str, func: &str) -> String {
    format!("heph.{plugin}.{func}")
}

fn sso_profile(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = display(plugin, "sso_profile");
    let profile = req_string(args, &func, "profile")?;
    let tool = req_string(args, &func, "tool")?;
    let bin = req_string(args, &func, "bin")?;
    let ttl = opt_string(args, &func, "ttl")?;
    let source = ExecSource::new([
        bin.as_str(),
        "configure",
        "export-credentials",
        "--profile",
        profile.as_str(),
        "--format",
        "process",
    ])
    .field("access_key_id", "AccessKeyId")
    .field("secret_access_key", "SecretAccessKey")
    .field("session_token", "SessionToken")
    .expires("Expiration")
    .kind(MaterialKind::Aws)
    .login([bin.as_str(), "sso", "login", "--profile", profile.as_str()])
    .tool(&tool)
    .ttl(ttl)
    .common(args)
    .present_unless_set(aws_process(&profile));
    Ok(source.build())
}

/// `heph.auth.aws_process(profile = <profile>)`.
fn aws_process(profile: &str) -> Value {
    Value::Map(HashMap::from([(
        "helper".to_string(),
        Value::Map(HashMap::from([
            ("dialect".to_string(), Value::String("aws".to_string())),
            ("profile".to_string(), Value::String(profile.to_string())),
        ])),
    )]))
}

fn ecr_login(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = display(plugin, "ecr_login");
    let tool = req_string(args, &func, "tool")?;
    let bin = req_string(args, &func, "bin")?;
    let ttl = opt_string(args, &func, "ttl")?;
    let mut run = vec![bin, "ecr".to_string(), "get-login-password".to_string()];
    if let Some(registry) = opt_string(args, &func, "registry")? {
        let region = ecr_region(&registry).ok_or_else(|| {
            anyhow::anyhow!(
                "{func}: `registry` must be an ECR registry host, \
                 `<account>.dkr.ecr.<region>.amazonaws.com`, got {registry:?}"
            )
        })?;
        run.extend(["--region".to_string(), region.to_string()]);
    }
    let source = ExecSource::new(run)
        .literal("username", "AWS")
        .kind(MaterialKind::Basic)
        .tool(&tool)
        .ttl(ttl)
        .common(args);
    Ok(source.build())
}

/// The region of an ECR registry host: `<account>.dkr.ecr[-fips].<region>.
/// amazonaws.com[.cn]`, the account twelve digits.
fn ecr_region(registry: &str) -> Option<&str> {
    let mut parts = registry.split('.');
    let account = parts.next()?;
    let ok_account = account.len() == 12 && account.bytes().all(|b| b.is_ascii_digit());
    if !ok_account || parts.next()? != "dkr" || !matches!(parts.next()?, "ecr" | "ecr-fips") {
        return None;
    }
    let region = parts.next()?;
    let ok_region = !region.is_empty()
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let rest: Vec<&str> = parts.collect();
    let ok_rest = matches!(
        rest.as_slice(),
        ["amazonaws", "com"] | ["amazonaws", "com", "cn"]
    );
    (ok_region && ok_rest).then_some(region)
}

#[cfg(test)]
mod tests;
