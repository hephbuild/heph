//! `heph.gcp.*`: the gcp plugin's BUILD functions (D3).
//!
//! Each expands to the `heph.auth.exec(...)` source an author would write by
//! hand over the gcloud CLI, taken from a tool target the workspace declares
//! (I3: heph runs the declared program, never a host `gcloud`). They hold
//! gcloud's conventions, and nothing else: the argv, the field map, the
//! ttl a missing expiry falls back to; and, for `token_env`, the file and variable gcloud and
//! Terraform read an access token from. Pure: they read only their arguments.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    ExecSource, common_params, exec_source_ty, login_ty, opt_argvs, opt_pass_env, opt_str_map,
    opt_string, pass_env_param, presentation_ty, pure_fn, req_string, req_strings, strs,
};
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;

/// The CLI's name in its tool, by default.
const BIN: &str = "gcloud";

/// A gcloud access token lives an hour. `config-helper` reports when the one
/// it prints ends; this bounds it only if that report is missing, which it
/// is when gcloud was itself handed a bare token (`auth/access_token_file`,
/// `CLOUDSDK_AUTH_ACCESS_TOKEN`): gcloud cannot tell its age, and neither can
/// heph, which counts this from its fetch.
pub const ACCESS_TOKEN_TTL: &str = "45m";

/// How long `config_helper = False`'s token is taken to live, counted from
/// heph's fetch: `gcloud auth print-access-token` prints a bare token and no
/// expiry. A gcloud access token lives an hour, but `print-access-token`
/// hands back gcloud's cached one, of any age, and refreshes it only in its
/// last 5 minutes: a fresh token has 60 minutes left, an old one as few as
/// 5. Overstating its life is the failure that breaks a build (heph presents
/// a token the server already refuses, and refreshes it too late), while
/// understating it costs another `gcloud` call. 5 minutes is the one guess
/// gcloud's own refresh rule makes true for every token it hands back. heph
/// then refreshes ahead about 2.5 minutes in (a 60 s skew margin and a
/// quarter of the life), and each refresh gets a new token once the cached
/// one enters its last 5 minutes.
pub const PRINT_ACCESS_TOKEN_TTL: &str = "5m";

/// What `config-helper` is asked to leave on the token it prints. gcloud
/// hands back its cached token until 5 minutes before it ends (285.0.0 on;
/// before that, until it ends), and heph refreshes material up to 6.5
/// minutes before its end (the 60 s skew margin, a lead of up to 5 minutes,
/// up to 30 s of jitter). So without this a refresh ahead got the same token
/// back, and a fresh acquisition could be a token with barely 5 minutes
/// left, which lapses while its consumer waits for a sandbox or cpu.
/// `--min-expiry` makes gcloud refresh a token with less than this left. At
/// 15 minutes every token heph acquires has at least 15 minutes left: a
/// refresh ahead always gets a new one, a consumer can wait about 14 minutes
/// before it lapses, and gcloud still refreshes only once in each token's
/// hour, not on every call. The AWS CLI keeps the same 15 minutes. gcloud
/// takes at most `1h`; the flag is there since 205.0.0.
const MIN_EXPIRY: &str = "--min-expiry=15m";

/// Where `gcloud config config-helper --format=json` puts the token and its
/// end (an RFC 3339 timestamp): the keys client-go's gcp auth provider read.
const TOKEN_PATH: &str = "credential.access_token";
const EXPIRY_PATH: &str = "credential.token_expiry";

/// `access_token`'s default `pass_env`: the variables that choose which
/// gcloud configuration, and so which login, the command reads.
/// `CLOUDSDK_CONFIG` moves the configuration directory,
/// `CLOUDSDK_ACTIVE_CONFIG_NAME` picks a named configuration in it, and
/// `CLOUDSDK_CORE_ACCOUNT` (the `core/account` property) picks which of its
/// credentialed accounts mints the token. `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`
/// (the `auth/credential_file_override` property) names a credentials file
/// gcloud reads in place of any login: `google-github-actions/auth` sets it
/// to the file it writes, so on GitHub Actions the command reads that file
/// and no `gcloud auth login --cred-file` step is needed. `config-helper`
/// mints the token from it and reports its expiry, as it does for a login.
/// `CLOUDSDK_CORE_PROJECT` is left out: an access token belongs to an
/// account, not a project, so it would key the stored token on a value that
/// does not change it. No variable that holds a token or names one
/// (`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`) is passed.
pub const PASS_ENV: [&str; 4] = [
    "CLOUDSDK_ACTIVE_CONFIG_NAME",
    "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
    "CLOUDSDK_CONFIG",
    "CLOUDSDK_CORE_ACCOUNT",
];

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
            vec![Param::optional("adc", ParamType::Bool, Value::Bool(true))],
            presentation_ty(),
            "Present an OAuth access token (kind `bearer`, as `heph.gcp.access_token` yields) \
             to gcloud, Terraform and every Google client library. The token is in a 0600 \
             file named by `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` (gcloud's \
             `auth/access_token_file`, so gcloud, and `gke-gcloud-auth-plugin` through it, \
             use the token), rewritten ahead of the token's expiry for as long as the run \
             lasts; gcloud re-reads it. By default (`adc = True`) heph also hands the token \
             to Application Default Credentials (presenter `gcp.adc`): every Google client \
             library, Terraform's google provider and `gke-gcloud-auth-plugin \
             --use_application_default_credentials`. `GOOGLE_APPLICATION_CREDENTIALS` names \
             an authorized-user document whose refresh goes to a token endpoint heph serves \
             on 127.0.0.1, on a port picked per run, for as long as the run lasts, with a \
             per-run secret only that 0600 document holds. It comes first in ADC's search, \
             ahead of a developer's own application_default_credentials.json, and a lapsed \
             token is refreshed when asked for. `GOOGLE_OAUTH_ACCESS_TOKEN` is presented \
             empty, with Terraform's other credential variables (`GOOGLE_CREDENTIALS`, \
             `GOOGLE_CLOUD_KEYFILE_JSON`, `GCLOUD_KEYFILE_JSON`), so Terraform uses ADC and \
             renews mid-apply; code that read that variable should read the token file. A \
             target or `pass_env` that sets `GOOGLE_APPLICATION_CREDENTIALS` or one of those \
             is refused; a runner's own environment is overridden. A client that only knows \
             the GCE metadata server is not served. Set the project in the target's own \
             `env` (`GOOGLE_CLOUD_PROJECT`, `CLOUDSDK_CORE_PROJECT`). `adc = False` serves \
             nothing: the token file, and the token in `GOOGLE_OAUTH_ACCESS_TOKEN`, a \
             snapshot handed over once (Terraform keeps the token it started with), exactly \
             the template presentation written out in docs/plugins/gcp.md. Pass it when the \
             consumer runs in a container, which cannot reach the host's 127.0.0.1 (but \
             under Linux `--network=host`), or uses a client library too old for the \
             `external_account_authorized_user` document (Go `golang.org/x/oauth2` before \
             v0.13.0). Client libraries ignore `GOOGLE_OAUTH_ACCESS_TOKEN`: under \
             `adc = False` they fall to the developer's own ADC.",
            token_env,
        ),
        pure_fn(
            plugin,
            "workload_identity",
            vec![
                Param::required("audience", ParamType::String),
                Param::optional("impersonate", ParamType::String, Value::Null()),
            ],
            presentation_ty(),
            "Present an OIDC token as Google **workload identity federation**: a \
             `0600` token file plus the `external_account` document ADC consumers know \
             how to use, pointed at by both `GOOGLE_APPLICATION_CREDENTIALS` and \
             `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. Setting the override as well as \
             the ADC variable is what collapses gcloud's two independent logins into \
             one credential. `audience` is the full pool-provider audience \
             (`//iam.googleapis.com/projects/…`); pass `impersonate` when the service \
             does not accept a federated identity directly — Cloud Run, kubectl from \
             inside GKE and HCP Terraform all require it.",
            workload_identity,
        ),
    ]
}

/// `heph.gcp.workload_identity(...)`: the token file, the `external_account`
/// document over it, and the two variables naming the document.
fn workload_identity(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.workload_identity");
    let audience = req_string(args, &func, "audience")?;
    let impersonate = match args.named.get("impersonate") {
        Some(Value::String(v)) if !v.is_empty() => Some(v.as_str()),
        _ => None,
    };
    let s = |v: &str| Value::String(v.to_string());
    let map = |pairs: Vec<(&str, Value)>| {
        Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    };
    Ok(map(vec![
        (
            "files",
            map(vec![
                ("token", s("${id_token}")),
                ("adc", s(&external_account(&audience, impersonate))),
            ]),
        ),
        (
            "env",
            map(vec![
                ("GOOGLE_APPLICATION_CREDENTIALS", s("${file:adc}")),
                ("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", s("${file:adc}")),
            ]),
        ),
    ]))
}

/// The `external_account` document `heph.gcp.workload_identity` writes.
///
/// The file-sourced form, rather than the URL-sourced one Google's own Action
/// writes: heph already holds the token and does not need to hand a caller a live
/// minting endpoint plus its bearer token.
///
/// Written out as a function with a test rather than inline, because it is the one
/// expansion most likely to be wrong if hand-typed and the failure is a message
/// from inside Google's SDK.
fn external_account(audience: &str, impersonate: Option<&str>) -> String {
    let mut doc = serde_json::json!({
        "type": "external_account",
        "audience": audience,
        "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
        "token_url": "https://sts.googleapis.com/v1/token",
        "credential_source": { "file": "${file:token}" },
    });
    if let Some(sa) = impersonate
        && let Some(obj) = doc.as_object_mut()
    {
        obj.insert(
            "service_account_impersonation_url".to_string(),
            serde_json::Value::String(format!(
                "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{sa}:generateAccessToken"
            )),
        );
    }
    doc.to_string()
}

/// `heph.gcp.token_env()`: the access token as a file gcloud reads, and,
/// by default, to Application Default Credentials through `<plugin>.adc`.
/// The template part is rendered by the `auth` plugin and the kind check
/// reads `${token}` off it: a bearer passes, an `id_token` or an `aws` key
/// does not (I14).
///
/// The file is rewritten before the token expires, for as long as the run
/// lasts (refresh ahead, `docs/CREDENTIALS.md`): gcloud re-reads it, so a
/// rollout that outlives the hour-long token keeps working.
///
/// `adc` (default true) adds a helper through `<plugin>.adc` (the configured
/// plugin name's), and leaves `GOOGLE_OAUTH_ACCESS_TOKEN` out of the
/// template (the helper presents it empty, with Terraform's other credential
/// variables, `adc::TERRAFORM_ENV`): the google provider prefers that
/// variable over Application Default Credentials, and it never renews, so
/// with it set a long apply dies with the token although heph's token
/// endpoint could have renewed it. The value depends only on the resolved
/// flag, never on whether it was written, so `token_env()` and
/// `token_env(adc = True)` are one presentation with one resolution key.
///
/// `adc = False` is the template alone, the token file and the variable (a
/// snapshot, handed over once: Terraform keeps the token it started with),
/// byte for byte the value `token_env()` was before ADC was its default, so
/// its resolution key is that one's.
fn token_env(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    // Filled with the declared default when not written.
    let adc = !matches!(args.named.get("adc"), Some(Value::Bool(false)));
    let s = |v: String| Value::String(v);
    let mut env = HashMap::from([(
        TOKEN_FILE_ENV.to_string(),
        s(format!("${{file:{TOKEN_FILE}}}")),
    )]);
    if !adc {
        env.insert(TOKEN_ENV.to_string(), s("${token}".to_string()));
    }
    let mut out = HashMap::from([
        (
            "files".to_string(),
            Value::Map(HashMap::from([(
                TOKEN_FILE.to_string(),
                s("${token}".to_string()),
            )])),
        ),
        ("env".to_string(), Value::Map(env)),
    ]);
    if adc {
        out.insert(
            "helper".to_string(),
            Value::Map(HashMap::from([(
                "presenter".to_string(),
                s(format!("{plugin}.{}", crate::adc::NAME)),
            )])),
        );
    }
    Ok(Value::Map(out))
}

fn access_token_def(plugin: &str) -> PluginFnDef {
    pure_fn(
        plugin,
        "access_token",
        with_common(vec![
            Param::required("tools", strs()),
            Param::optional("bin", ParamType::String, Value::String(BIN.to_string())),
            Param::optional("ttl", ParamType::String, Value::Null()),
            Param::optional("login", login_ty(), Value::Null()),
            Param::optional("env", ParamType::map(ParamType::String), Value::Null()),
            Param::optional("config_helper", ParamType::Bool, Value::Bool(true)),
            pass_env_param(&PASS_ENV),
        ]),
        exec_source_ty(),
        "A source over gcloud's own login: runs `<bin> config config-helper --format=json \
         --min-expiry=15m` from its `tools` (one tool target or a list of them, in order; \
         `<bin>` must name a file one of them provides; gcloud 205.0.0 or later) and yields \
         kind `bearer`, `token` read from `credential.access_token` and expiring at \
         `credential.token_expiry`. gcloud hands back a cached token, refreshed only once \
         it has less than 15 minutes left, so the reported expiry, not a fixed age, says \
         when to ask again. `config-helper` is a hidden gcloud command: `config_helper = \
         False` runs the documented `<bin> auth print-access-token` instead, whose bare \
         token reports no expiry and is taken to live `ttl` (default `5m`: gcloud hands \
         back a cached token with at least that left). `heph auth login` runs `<bin> auth login`, or `login` \
         instead (one argv or a list of argvs, as `heph.auth.exec` takes it; `[]` declares \
         none; each argv[0] must name a file a tool provides). `env` sets variables for the \
         command and its login, as `heph.auth.exec`'s `env` does (`${workspace}` is the \
         workspace root): `{\"CLOUDSDK_CONFIG\": \"${workspace}/.gcloud\"}` keeps gcloud's \
         state in the workspace. `pass_env` names host variables handed to the command, \
         as `heph.auth.exec`'s `pass_env` does: by default the ones that choose gcloud's \
         configuration and account (`CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME`, \
         `CLOUDSDK_CORE_ACCOUNT`) and the credentials file that overrides its login \
         (`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, which `google-github-actions/auth` \
         sets), so the login your shell selects is the one read, and their values key \
         the stored token. A list replaces the default, `[]` passes \
         none; `env` wins a name both set. `bin` (default `gcloud`) is the CLI's file \
         name in the tools; `ttl` (default `45m` with `config_helper`, `5m` without) \
         bounds a token whose expiry is missing. It is exactly the `heph.auth.exec(...)` \
         written out in docs/plugins/gcp.md.",
        access_token,
    )
}

fn with_common(mut own: Vec<Param>) -> Vec<Param> {
    own.extend(common_params());
    own
}

fn access_token(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.access_token");
    let tools = req_strings(args, &func, "tools")?;
    let bin = req_string(args, &func, "bin")?;
    let config_helper = match args.named.get("config_helper") {
        None | Some(Value::Null() | Value::Bool(true)) => true,
        Some(Value::Bool(false)) => false,
        Some(other) => anyhow::bail!("{func}: `config_helper` must be a bool, got {other:?}"),
    };
    let ttl = opt_string(args, &func, "ttl")?;
    let login = opt_argvs(args, &func, "login")?;
    let env = opt_str_map(args, &func, "env")?;
    let pass_env = opt_pass_env(args, &func)?;
    let (mut source, default_ttl) = if config_helper {
        let source = ExecSource::new([
            bin.as_str(),
            "config",
            "config-helper",
            "--format=json",
            MIN_EXPIRY,
        ])
        .field("token", TOKEN_PATH)
        .expires(EXPIRY_PATH);
        (source, ACCESS_TOKEN_TTL)
    } else {
        // Stdout is the bare token, read raw into `bearer`'s one field.
        let source = ExecSource::new([bin.as_str(), "auth", "print-access-token"]);
        (source, PRINT_ACCESS_TOKEN_TTL)
    };
    source = source.kind("bearer");
    let ttl = Some(ttl.unwrap_or_else(|| default_ttl.to_string()));
    source = match login {
        None => source.login([bin.as_str(), "auth", "login"]),
        Some(argvs) => argvs.into_iter().fold(source, ExecSource::login),
    };
    Ok(source
        .tools(tools)
        .env(env)
        .pass_env(pass_env)
        .ttl(ttl)
        .common(args)
        .build())
}

#[cfg(test)]
mod tests;
