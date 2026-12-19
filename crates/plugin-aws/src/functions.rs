//! `heph.aws.*`: the aws plugin's BUILD functions (D3).
//!
//! The sources (`sso_profile`, `ecr_login`) each expand to the
//! `heph.auth.exec(...)` source an author would write by hand over the AWS
//! CLI, taken from a tool target the workspace declares (I3: heph runs the
//! declared program, never a host `aws`). The presentations (`process`,
//! `web_identity`) expand to the dict an author would write for this plugin's
//! `aws` presenter, or the web-identity variables the AWS SDKs read. They hold
//! AWS's conventions, and nothing else: the argv, the field names, ECR's
//! `AWS` username, the variable names. Pure: they read only their arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, login_ty, opt_argvs, opt_str_map, opt_string,
    presentation_ty_with, pure_fn, req_string, req_strings, strs,
};
use hplugin::credential::helper_dict_ty;
use hplugin::function::{FnArgs, PluginFnDef};

/// What a function presenting through the `aws` presenter returns.
fn aws_presentation_ty() -> ParamType {
    presentation_ty_with(helper_dict_ty(crate::PLUGIN, &crate::aws_helper_fields()))
}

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
                Param::required("tools", strs()),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::Null()),
                Param::optional("login", login_ty(), Value::Null()),
                Param::optional("env", ParamType::map(ParamType::String), Value::Null()),
            ]),
            exec_source_ty(),
            "A source over an AWS SSO (IAM Identity Center) profile: runs `<bin> configure \
             export-credentials --profile <profile> --format process` from its `tools` \
             (one tool target or a list of them, in order; `<bin>` must name a file one of \
             them provides) and yields kind `aws` (`access_key_id`, `secret_access_key`, \
             `session_token`, expiring at `Expiration`). `heph auth login` runs `<bin> sso \
             login --profile <profile>`, or `login` instead (one argv or a list of argvs, as \
             `heph.auth.exec` takes it; `[]` declares none); each login argv[0] must name a \
             file a tool provides too, so a login script (or its interpreter) goes in \
             `tools`. `env` sets variables for the command and its login, as \
             `heph.auth.exec`'s `env` does (`${workspace}` is the workspace root): \
             `{\"AWS_CONFIG_FILE\": \"${workspace}/tools/aws/config\"}` reads a config the \
             repository commits. Presented by default as \
             `heph.aws.process(profile = <profile>)`; `present` replaces that. `bin` \
             (default `aws`) is the CLI's file name in the tools; `ttl` bounds material that \
             reports no expiry. It is exactly the `heph.auth.exec(...)` written out in \
             docs/plugins/aws.md.",
            sso_profile,
        ),
        pure_fn(
            plugin,
            "ecr_login",
            with_common(vec![
                Param::required("tools", strs()),
                Param::optional("registry", ParamType::String, Value::Null()),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::String(ECR_TTL.to_string())),
            ]),
            exec_source_ty(),
            "A source over Amazon ECR's registry password: runs `<bin> ecr get-login-password` \
             from its `tools` (one tool target or a list of them; `<bin>` must name a file \
             one of them provides) and yields kind `basic`, username the literal `AWS` and \
             password the CLI's output. With `registry` \
             (`<account>.dkr.ecr.<region>.amazonaws.com`), it passes `--region <region>`. \
             Give the AWS identity it runs as with `credentials = [<aws credential>]`, and \
             present it with `heph.oci.docker([...])` on the credential. `ttl` (default `11h`) \
             re-acquires before the 12-hour token ends. It is exactly the \
             `heph.auth.exec(...)` written out in docs/plugins/aws.md.",
            ecr_login,
        ),
        pure_fn(
            plugin,
            "process",
            profile_params(),
            aws_presentation_ty(),
            "Present the credential as an AWS **credential process**: heph writes a \
             config file naming `heph __auth-helper aws <addr>` as a profile's \
             `credential_process`, and points `AWS_CONFIG_FILE` at it. The only AWS \
             shape that survives expiry mid-run, because the SDK re-invokes the helper \
             whenever it needs a fresh credential. Without `profile` it is \
             `[default]`. With `profile = \"ecr\"` it is `[profile ecr]`, which the \
             target selects with `aws --profile ecr`; `default = True` makes it \
             `[default]` too, which is how to choose what a tool naming no profile \
             uses. `AWS_PROFILE` is always presented: `default` when some credential \
             is `[default]`, otherwise a name no section has, so a tool naming no \
             profile fails rather than reach an ambient identity. Every AWS \
             credential on one target shares one generated file, so a target can use \
             one account per profile.",
            |_, args| {
                let mut helper = vec![("presenter", s(crate::PLUGIN))];
                helper.extend(profile_fields(args));
                Ok(map(vec![("helper", map(helper))]))
            },
        ),
        pure_fn(
            plugin,
            "web_identity",
            {
                let mut p = vec![
                    Param::required("role", ParamType::String),
                    Param::optional("session_name", ParamType::String, s("heph")),
                ];
                p.extend(profile_params());
                p
            },
            aws_presentation_ty(),
            "Present an OIDC token as an AWS web identity: a `0600` token file plus \
             `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN` and \
             `AWS_ROLE_SESSION_NAME`. heph performs **no token exchange** — the AWS \
             SDK does it, and re-reads the token file on every refresh, so a long \
             build is fine as long as something keeps the file current. \
             Without `profile` it expands to exactly `{\"files\": {\"token\": \
             \"${id_token}\"}, \"env\": {...three variables...}}`. With `profile` \
             the three become a `[profile <name>]` section (`role_arn`, \
             `web_identity_token_file`, `role_session_name`) in the target's one \
             generated AWS config instead, so the CI half of a credential can carry \
             the same profile as its `heph.aws.process(profile = …)` laptop half.",
            web_identity,
        ),
    ]
}

/// `profile` and `default`, which both presentation functions take.
fn profile_params() -> Vec<Param> {
    vec![
        Param::optional("profile", ParamType::String, Value::Null()),
        Param::optional("default", ParamType::Bool, Value::Bool(false)),
    ]
}

/// The helper fields `profile` and `default` set, when the author passed them.
fn profile_fields(args: &FnArgs) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    if let Some(p) = nonempty(args, "profile") {
        out.push(("profile", s(p)));
    }
    if let Some(d @ Value::Bool(true)) = args.named.get("default") {
        out.push(("default", d.clone()));
    }
    out
}

/// A string argument, `None` when absent or empty.
fn nonempty(args: &FnArgs, name: &str) -> Option<String> {
    match args.named.get(name) {
        Some(Value::String(v)) if !v.is_empty() => Some(v.clone()),
        _ => None,
    }
}

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

fn map(pairs: Vec<(&str, Value)>) -> Value {
    Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn web_identity(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = display(plugin, "web_identity");
    let role = req_string(args, &func, "role")?;
    let session = nonempty(args, "session_name").unwrap_or_else(|| "heph".to_string());
    let token = (
        "files",
        map(vec![(crate::AWS_WEB_IDENTITY_TOKEN_FILE, s("${id_token}"))]),
    );
    if nonempty(args, "profile").is_some() {
        let mut helper = vec![
            ("presenter", s(crate::PLUGIN)),
            ("role", s(role)),
            ("session_name", s(session)),
        ];
        helper.extend(profile_fields(args));
        return Ok(map(vec![token, ("helper", map(helper))]));
    }
    if matches!(args.named.get("default"), Some(Value::Bool(true))) {
        anyhow::bail!(
            "{func}: `default = True` needs a `profile` — without one the role is \
             presented through the environment, which every tool already uses"
        );
    }
    Ok(map(vec![
        token,
        (
            "env",
            map(vec![
                ("AWS_WEB_IDENTITY_TOKEN_FILE", s("${file:token}")),
                ("AWS_ROLE_ARN", s(role)),
                ("AWS_ROLE_SESSION_NAME", s(session)),
            ]),
        ),
    ]))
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
    let tools = req_strings(args, &func, "tools")?;
    let bin = req_string(args, &func, "bin")?;
    let ttl = opt_string(args, &func, "ttl")?;
    let login = opt_argvs(args, &func, "login")?;
    let env = opt_str_map(args, &func, "env")?;
    let mut source = ExecSource::new([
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
    .kind(crate::AWS_KIND);
    source = match login {
        None => source.login([bin.as_str(), "sso", "login", "--profile", profile.as_str()]),
        Some(argvs) => argvs.into_iter().fold(source, ExecSource::login),
    };
    source = source
        .tools(tools)
        .env(env)
        .ttl(ttl)
        .common(args)
        .present_unless_set(aws_process(&profile));
    Ok(source.build())
}

/// `heph.aws.process(profile = <profile>)`.
fn aws_process(profile: &str) -> Value {
    map(vec![(
        "helper",
        map(vec![
            ("presenter", s(crate::PLUGIN)),
            ("profile", s(profile)),
        ]),
    )])
}

fn ecr_login(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = display(plugin, "ecr_login");
    let tools = req_strings(args, &func, "tools")?;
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
        .kind("basic")
        .tools(tools)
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
