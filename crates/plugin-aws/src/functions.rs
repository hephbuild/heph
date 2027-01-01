//! `heph.aws.*`: the BUILD functions of the aws plugin.
//!
//! `sso_profile` and `ecr_login` are sources. Each one expands to the
//! `heph.auth.exec(...)` that an author would write by hand for the AWS CLI. The
//! CLI comes from a tool target that the workspace declares: heph never runs the
//! host's `aws`. `sso_account` expands to the source of the same name.
//!
//! `process`, `web_identity` and `s3_auth` are presentations. They expand to the
//! settings of one of this plugin's presenters, or to the web-identity variables
//! that the AWS SDKs read.
//!
//! These functions hold only AWS's conventions: the argv, the field names, ECR's
//! `AWS` username, the variable names. They are pure: they read only their
//! arguments. `s3_object` declares targets, and is in [`crate::s3_object`].

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, login_ty, opt_argvs, opt_pass_env, opt_str_map,
    opt_string, pass_env_param, presentation_ty, presentation_ty_with, pure_fn, req_string,
    req_strings, strs,
};
use hplugin::credential::helper_dict_ty;
use hplugin::function::{FnArgs, PluginFnDef};

/// `sso_profile`'s default `pass_env`: the variables that choose which files
/// the CLI reads the profile from. `AWS_PROFILE` is left out: the command
/// names its profile (`--profile`), which wins over the variable. Passing it
/// would key the stored session on a value that does not change it. No
/// variable holding a key or token (`AWS_ACCESS_KEY_ID`, …) is passed.
pub const SSO_PROFILE_PASS_ENV: [&str; 2] = ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"];

/// `ecr_login`'s default `pass_env`: none. Its identity is the credential it
/// names in `credentials`, whose `aws` presentation sets `AWS_CONFIG_FILE`
/// and `AWS_PROFILE` for the command; a host value passed for either would
/// clash with it, which heph refuses.
pub const ECR_LOGIN_PASS_ENV: [&str; 0] = [];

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
                pass_env_param(&SSO_PROFILE_PASS_ENV),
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
             repository commits. `pass_env` names host variables handed to the command and \
             keyed into the stored session, as `heph.auth.exec`'s `pass_env` does: by \
             default `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE`, so the files your \
             shell selects are the ones read (`AWS_PROFILE` is not: `--profile` wins). A \
             list replaces the default, `[]` passes none; `env` wins a name both set. \
             Presented by default as \
             `heph.aws.process(profile = <profile>)`; `present` replaces that. `bin` \
             (default `aws`) is the CLI's file name in the tools; `ttl` bounds material that \
             reports no expiry. It is exactly the `heph.auth.exec(...)` written out in \
             docs/plugins/aws.md.",
            sso_profile,
        ),
        pure_fn(
            plugin,
            crate::sso_account::NAME,
            with_common(vec![
                Param::required("account_id", ParamType::String),
                Param::required("start_url", ParamType::String),
                Param::required("sso_region", ParamType::String),
                Param::required("tools", strs()),
                Param::optional("role", ParamType::String, Value::Null()),
                Param::optional(
                    "session",
                    ParamType::String,
                    Value::String(SSO_SESSION.to_string()),
                ),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ]),
            sso_account_ty(plugin),
            "A source over an IAM Identity Center (AWS SSO) account, with no profile in \
             `~/.aws/config`: heph generates the AWS config in its per-user state and runs \
             `<bin>` from its `tools` (one tool target or a list of them) with `HOME` and \
             `AWS_CONFIG_FILE` there. `heph auth login` signs in to the session \
             (`<bin> sso login --sso-session <session> --use-device-code`, aws CLI 2.22.0 or \
             later) and picks the role: `role` when given, else the only role you have in \
             `account_id`, else a choice it asks once and keeps (with no terminal, \
             `HEPH_AWS_ROLE_<account_id>=<role>` answers it). A build runs `<bin> configure \
             export-credentials` and yields kind `aws`; it never prompts, and a signed-out \
             session fails with the `heph auth login` hint. `start_url` is the portal URL \
             (`https://<directory>.awsapps.com/start`), `sso_region` the directory's region; \
             accounts naming the same `start_url`, `sso_region` and `session` share one \
             sign-in. Presented by default as `heph.aws.process()`; `present` replaces that. \
             `ttl` bounds material that reports no expiry. See docs/plugins/aws.md.",
            sso_account,
        ),
        pure_fn(
            plugin,
            "ecr_login",
            with_common(vec![
                Param::required("tools", strs()),
                Param::optional("registry", ParamType::String, Value::Null()),
                Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
                Param::optional("ttl", ParamType::String, Value::String(ECR_TTL.to_string())),
                pass_env_param(&ECR_LOGIN_PASS_ENV),
            ]),
            exec_source_ty(),
            "A source over Amazon ECR's registry password: runs `<bin> ecr get-login-password` \
             from its `tools` (one tool target or a list of them; `<bin>` must name a file \
             one of them provides) and yields kind `basic`, username the literal `AWS` and \
             password the CLI's output. With `registry` \
             (`<account>.dkr.ecr.<region>.amazonaws.com`), it passes `--region <region>`. \
             Give the AWS identity it runs as with `credentials = [<aws credential>]`, and \
             present it with `heph.oci.docker([...])` on the credential. `ttl` (default `11h`) \
             re-acquires before the 12-hour token ends. `pass_env` (default `[]`: the \
             identity is the one `credentials` presents, and a host `AWS_CONFIG_FILE` or \
             `AWS_PROFILE` would clash with it) names host variables handed to the command, \
             as `heph.auth.exec`'s `pass_env` does. It is exactly the \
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
        pure_fn(
            plugin,
            "s3_auth",
            vec![
                Param::optional("endpoint", ParamType::String, Value::Null()),
                Param::optional("region", ParamType::String, Value::Null()),
            ],
            presentation_ty_with(helper_dict_ty(
                crate::s3::COMPONENT,
                &crate::s3::s3_helper_fields(),
            )),
            "Sign the S3 downloads that heph's own drivers send (`http_fetch`) with the \
             credential's key pair, and its session token when it has one. Each request gets \
             a signature of its own; the keys are never sent, nor written to a file. A URL that \
             the credential does not cover fails instead of being fetched without it. For a \
             target that runs the aws CLI or an AWS SDK, use `heph.aws.process`.\n\n\
             Without `endpoint` it signs for AWS's own S3 hosts, over https, in the region the \
             host names. `region` is only needed for `s3.amazonaws.com`, which names none and \
             is signed as `us-east-1`.\n\n\
             With `endpoint` (`https://objects.acme.dev`) it signs for that S3-compatible \
             store: any path on that scheme, host and port, and the same with a bucket name as \
             one more label before the host. `region` is the one the store signs for (default \
             `us-east-1`). Only a loopback `endpoint` may use http.",
            s3_auth,
        ),
        crate::s3_object::function(plugin),
    ]
}

/// `heph.aws.s3_auth(endpoint, region)`: the `aws.s3` helper.
fn s3_auth(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = display(plugin, "s3_auth");
    let config = crate::s3::S3Config {
        endpoint: opt_string(args, &func, "endpoint")?,
        region: opt_string(args, &func, "region")?,
    };
    config.scope().with_context(|| func)?;
    let mut helper = vec![("presenter", s(crate::s3::COMPONENT))];
    helper.extend(config.endpoint.map(|v| ("endpoint", s(v))));
    helper.extend(config.region.map(|v| ("region", s(v))));
    Ok(map(vec![("helper", map(helper))]))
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
    let pass_env = opt_pass_env(args, &func)?;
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
        .pass_env(pass_env)
        .ttl(ttl)
        .common(args)
        .present_unless_set(aws_process(&profile));
    Ok(source.build())
}

/// `heph.aws.sso_account`'s default session name.
const SSO_SESSION: &str = "heph";

/// What `heph.aws.sso_account` returns: the component source dict.
fn sso_account_ty(plugin: &str) -> ParamType {
    let s = || ParamType::String;
    ParamType::strukt(vec![
        (
            "kind",
            ParamType::literal(format!("{plugin}.{}", crate::sso_account::NAME)),
        ),
        (
            "config",
            ParamType::strukt(vec![
                ("account_id", s()),
                ("start_url", s()),
                ("sso_region", s()),
                ("session", s()),
                ("role", s()),
                ("bin", s()),
                ("ttl", s()),
            ]),
        ),
        ("tools", ParamType::list(s())),
        ("when", s()),
        ("credentials", strs()),
        ("present", presentation_ty()),
        ("hint", s()),
    ])
}

/// `heph.aws.sso_account(...)`: the `<plugin>.sso_account` source, every
/// argument checked here so a bad one is reported where it was written, and
/// `start_url` normalised.
fn sso_account(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    use crate::sso_account::check;
    let func = display(plugin, crate::sso_account::NAME);
    let refuse = |arg: &str, why: String| anyhow::anyhow!("{func}: `{arg}` {why}");
    let account_id = req_string(args, &func, "account_id")?;
    check::account_id(&account_id).map_err(|w| refuse("account_id", w))?;
    let start_url = check::start_url(&req_string(args, &func, "start_url")?)
        .map_err(|w| refuse("start_url", w))?;
    let sso_region = req_string(args, &func, "sso_region")?;
    check::sso_region(&sso_region).map_err(|w| refuse("sso_region", w))?;
    let session = req_string(args, &func, "session")?;
    check::session(&session).map_err(|w| refuse("session", w))?;
    let role = opt_string(args, &func, "role")?;
    if let Some(role) = &role {
        check::role(role).map_err(|w| refuse("role", w))?;
    }
    let bin = req_string(args, &func, "bin")?;
    check::bin(&bin).map_err(|w| refuse("bin", w))?;
    let ttl = opt_string(args, &func, "ttl")?;
    if let Some(ttl) = &ttl {
        check::ttl(ttl).map_err(|w| refuse("ttl", w))?;
    }
    let tools = req_strings(args, &func, "tools")?;

    let mut config = vec![
        ("account_id", s(account_id)),
        ("start_url", s(start_url)),
        ("sso_region", s(sso_region)),
        ("session", s(session)),
        ("bin", s(bin)),
    ];
    config.extend(role.map(|r| ("role", s(r))));
    config.extend(ttl.map(|t| ("ttl", s(t))));
    let mut out = vec![
        ("kind", s(format!("{plugin}.{}", crate::sso_account::NAME))),
        ("config", map(config)),
        ("tools", Value::List(tools.into_iter().map(s).collect())),
    ];
    let mut present = false;
    for k in hplugin::credential::declare::COMMON_KEYS {
        if let Some(v) = args.named.get(k)
            && !matches!(v, Value::Null())
        {
            present |= k == "present";
            out.push((k, v.clone()));
        }
    }
    if !present {
        out.push(("present", aws_process_default()));
    }
    Ok(map(out))
}

/// `heph.aws.process()`: the `[default]` profile.
fn aws_process_default() -> Value {
    map(vec![("helper", map(vec![("presenter", s(crate::PLUGIN))]))])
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
    let pass_env = opt_pass_env(args, &func)?;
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
        .pass_env(pass_env)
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
