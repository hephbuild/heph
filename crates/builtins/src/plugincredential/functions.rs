//! `heph.auth.*` — the ergonomic layer over the credential vocabulary.
//!
//! Every function here is a plain function returning a plain dict a BUILD file
//! could have written by hand. None of them is privileged, and that is the
//! property that keeps this from becoming a place behaviour hides: there is
//! nothing a preset can express that the primitives cannot.
//!
//! What they buy is real all the same. A wrong argument fails at BUILD
//! evaluation instead of at run time, which a magic string like
//! `present = "aws"` can never do; the LSP completes and documents them; and
//! `heph inspect functions` lists them. Above all, the *presentation* presets
//! encode third-party wire formats with exactly one correct spelling — the AWS
//! web-identity variables, Google's `external_account` document, the Docker
//! credHelpers map — and hand-rolling those is how you get a subtly wrong one.
//!
//! # Why there are no source presets
//!
//! There is no `heph.auth.vault()`, no `heph.auth.op()`, no `heph.auth.aws_sso()`,
//! and this is a rule rather than a gap. That list has no end — every secret
//! manager, every cloud CLI, every internal tool at every company — and each entry
//! would be a workflow frozen into a plugin, ageing badly, for no gain over four
//! lines of [`exec`](super::source::SourceKind::Exec) with a field map. A source is
//! `exec` with a field map, or it is a target.
//!
//! A *presentation* preset is the opposite case: the format is fixed by a vendor,
//! the set is small and known, and a hand-typed one fails silently inside somebody
//! else's SDK. That asymmetry is the whole rule.
//!
//! `gcp_workload_identity` is a source, but on the presentation side of that
//! line. It adds no kind and runs no tool: it is an `oidc` source plus the
//! `gcp` presentation, and it exists because Google's federation writes one
//! fact, the provider's resource name, as two audiences in two spellings, one
//! on the source and one on the presentation. Getting either wrong is an
//! `invalid_grant` from inside Google's SDK. That is the criterion for any
//! future one: a source function is admitted only when it derives a value the
//! author would otherwise have to spell twice, adds no kind and runs no tool.

use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::htspec::FromSpecValue;
use std::collections::HashMap;
use std::sync::Arc;

use super::present::Dialect;
use super::source::{InlineKind, OIDC_PROVIDERS};

// ---------------------------------------------------------------------------
// Signature helpers
// ---------------------------------------------------------------------------

/// One string or a list of them — what the parser's `Vec<String>` decoding
/// accepts, so the two cannot disagree.
pub(crate) fn strs() -> ParamType {
    <Vec<String> as FromSpecValue>::spec_param_type()
}

fn str_map() -> ParamType {
    ParamType::map(ParamType::String)
}

/// `oidc`'s `provider`: one of [`OIDC_PROVIDERS`], the list the parser checks.
fn oidc_provider_ty() -> ParamType {
    ParamType::one_of(OIDC_PROVIDERS.iter().copied())
}

/// `present.helper`: a dialect name, or the dict whose keys [`Helper`]'s
/// derive owns — the two shapes `parse_helper` dispatches on.
///
/// [`Helper`]: super::present::Helper
pub(crate) fn helper_ty() -> ParamType {
    let dialect = <Dialect as FromSpecValue>::spec_param_type();
    ParamType::union(vec![
        dialect.clone(),
        ParamType::strukt(vec![
            ("dialect", dialect),
            ("registries", strs()),
            ("hosts", strs()),
            ("audience", ParamType::String),
            ("impersonate", ParamType::String),
            ("profile", ParamType::String),
            ("default", ParamType::Bool),
            ("role", ParamType::String),
            ("session_name", ParamType::String),
        ]),
    ])
}

/// The shape a presentation preset returns.
///
/// Written out rather than left as "some map", because the return value **is**
/// checked: a preset returning something a `present =` cannot accept would
/// otherwise fail one layer down, in the credential driver's parser, with no
/// mention of the preset that produced it.
pub(crate) fn presentation_ty() -> ParamType {
    ParamType::strukt(vec![
        ("env", str_map()),
        ("files", str_map()),
        ("helper", helper_ty()),
    ])
}

/// `profile` and `default`, which both AWS presets take.
fn aws_profile_params() -> Vec<Param> {
    vec![
        Param::optional("profile", ParamType::String, Value::Null()),
        Param::optional("default", ParamType::Bool, Value::Bool(false)),
    ]
}

/// The helper fields `profile` and `default` set, when the author passed them.
fn aws_profile_fields(args: &FnArgs) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    if let Some(p) = opt_str(args, "profile") {
        out.push(("profile", s(p)));
    }
    if let Some(d @ Value::Bool(true)) = args.named.get("default") {
        out.push(("default", d.clone()));
    }
    out
}

/// The shape a source constructor returns: one struct covering every inline
/// kind's fields, which is what the driver's own schema says too.
pub(crate) fn source_ty() -> ParamType {
    ParamType::strukt(vec![
        (
            "kind",
            ParamType::one_of(InlineKind::ALL.iter().map(|k| k.name())),
        ),
        ("when", ParamType::String),
        ("credentials", strs()),
        ("present", presentation_ty()),
        ("hint", ParamType::String),
        ("names", strs()),
        ("path", ParamType::String),
        ("run", strs()),
        ("fields", str_map()),
        ("expires", ParamType::String),
        // One argv, or a list of argvs each of which may be a bare string —
        // `parse_login`'s two shapes.
        ("login", ParamType::list(strs())),
        ("runner", ParamType::String),
        ("env", str_map()),
        ("paths", str_map()),
        ("provider", oidc_provider_ty()),
        ("audience", ParamType::String),
    ])
}

/// One entry of a credential's `sources`: a target address, or an inline
/// source — the two shapes [`SourceDecl::parse`] dispatches on.
///
/// [`SourceDecl::parse`]: super::source::SourceDecl::parse
pub(crate) fn source_entry_ty() -> ParamType {
    ParamType::union(vec![ParamType::String, source_ty()])
}

/// The four fields every source constructor accepts, appended to its own named
/// params so they are not repeated per row.
fn common_source_params() -> Vec<Param> {
    vec![
        Param::optional("when", ParamType::String, Value::Null()),
        Param::optional("credentials", strs(), Value::Null()),
        Param::optional("present", presentation_ty(), Value::Null()),
        Param::optional("hint", ParamType::String, Value::Null()),
    ]
}

/// Apply the common source fields onto a constructed source dict.
fn apply_common(out: &mut HashMap<String, Value>, args: &FnArgs) {
    for key in ["when", "credentials", "present", "hint"] {
        if let Some(v) = args.named.get(key)
            && !matches!(v, Value::Null())
        {
            out.insert(key.to_string(), v.clone());
        }
    }
}

fn map(pairs: Vec<(&str, Value)>) -> Value {
    Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

/// A named argument that must be present and a string.
fn req_str(args: &FnArgs, name: &str, func: &str) -> anyhow::Result<String> {
    match args.named.get(name) {
        Some(Value::String(v)) if !v.is_empty() => Ok(v.clone()),
        Some(Value::String(_)) | None | Some(Value::Null()) => {
            anyhow::bail!("heph.auth.{func}: `{name}` is required and must be a non-empty string")
        }
        Some(other) => anyhow::bail!("heph.auth.{func}: `{name}` must be a string, got {other:?}"),
    }
}

fn opt_str(args: &FnArgs, name: &str) -> Option<String> {
    match args.named.get(name) {
        Some(Value::String(v)) if !v.is_empty() => Some(v.clone()),
        _ => None,
    }
}

/// The first positional, as a list of strings.
fn positional_strings(args: &FnArgs, func: &str, what: &str) -> anyhow::Result<Vec<String>> {
    let Some(v) = args.positional.first() else {
        anyhow::bail!("heph.auth.{func}: {what} is required")
    };
    let out = super::present::strings(v, what)?;
    if out.is_empty() {
        anyhow::bail!("heph.auth.{func}: {what} must not be empty");
    }
    Ok(out)
}

/// A `PluginFn` implemented by a plain closure over `FnArgs`.
///
/// Every function here is pure — it reads no filesystem, resolves no target, and
/// never touches the network. That is deliberate and load-bearing: a preset that
/// could *look something up* would be a place where a credential's behaviour
/// depends on where the BUILD file was evaluated, which is precisely what the
/// chain exists to make explicit.
struct PureFn(fn(&FnArgs) -> anyhow::Result<Value>);

#[async_trait]
impl PluginFn for PureFn {
    async fn call(&self, _ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        (self.0)(&args).map(FnOutcome::from)
    }
}

fn def(
    name: &str,
    positional: Vec<Param>,
    mut named: Vec<Param>,
    returns: ParamType,
    doc: &str,
    f: fn(&FnArgs) -> anyhow::Result<Value>,
) -> PluginFnDef {
    named.sort_by_key(|p| p.name);
    PluginFnDef {
        name: name.to_string(),
        signature: FnSignature {
            positional,
            named,
            variadic: None,
            returns,
        },
        doc: doc.to_string(),
        func: Arc::new(PureFn(f)),
    }
}

fn source_def(
    name: &str,
    positional: Vec<Param>,
    own: Vec<Param>,
    doc: &str,
    f: fn(&FnArgs) -> anyhow::Result<Value>,
) -> PluginFnDef {
    let mut named = own;
    named.extend(common_source_params());
    def(name, positional, named, source_ty(), doc, f)
}

/// A presentation preset.
fn present_def(
    name: &str,
    positional: Vec<Param>,
    named: Vec<Param>,
    doc: &str,
    f: fn(&FnArgs) -> anyhow::Result<Value>,
) -> PluginFnDef {
    def(name, positional, named, presentation_ty(), doc, f)
}

// ---------------------------------------------------------------------------
// The functions
// ---------------------------------------------------------------------------

pub fn definitions() -> Vec<PluginFnDef> {
    vec![
        // ---- source constructors ----
        source_def(
            "env",
            vec![Param::required("names", strs())],
            vec![],
            "A source reading host environment variables. Probes that each is set. \
             Yields one material field per name, lowercased: `env([\"GITHUB_TOKEN\"])` \
             yields `${github_token}`.",
            |args| {
                let names = positional_strings(args, "env", "`names`")?;
                let mut out = HashMap::from([
                    ("kind".to_string(), s("env")),
                    (
                        "names".to_string(),
                        Value::List(names.into_iter().map(Value::String).collect()),
                    ),
                ]);
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "file",
            vec![Param::required("path", ParamType::String)],
            vec![
                Param::optional("fields", str_map(), Value::Null()),
                Param::optional("expires", ParamType::String, Value::Null()),
            ],
            "A source reading a file on the host. Probes that the path exists. With \
             `fields` the file is parsed as JSON and each field is picked out by a \
             (possibly dotted) key; without it the whole file becomes `${value}`. \
             `expires` names the JSON key carrying the expiry — an absolute timestamp \
             or a duration in seconds, told apart by type, since vendors do both.",
            |args| {
                let path = match args.positional.first() {
                    Some(Value::String(p)) if !p.is_empty() => p.clone(),
                    _ => anyhow::bail!("heph.auth.file: `path` is required"),
                };
                let mut out = HashMap::from([
                    ("kind".to_string(), s("file")),
                    ("path".to_string(), s(path)),
                ]);
                for k in ["fields", "expires"] {
                    if let Some(v) = args.named.get(k)
                        && !matches!(v, Value::Null())
                    {
                        out.insert(k.to_string(), v.clone());
                    }
                }
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "exec",
            vec![Param::required("run", strs())],
            vec![
                Param::optional("fields", str_map(), Value::Null()),
                Param::optional("expires", ParamType::String, Value::Null()),
                Param::optional("login", ParamType::list(strs()), Value::Null()),
                Param::optional("runner", ParamType::String, Value::Null()),
                Param::optional("env", str_map(), Value::Null()),
            ],
            "A source running one command whose **stdout** is the credential. Probes \
             that `run[0]` resolves inside `runner`, then runs it there. Stdout is JSON \
             and `fields` maps material field → JSON key (keys may be dotted paths). \
             `login` is a *list* of argvs, because some tools keep more than one login \
             store; `heph auth login` runs them when the probe skips this source or \
             acquiring from it fails, and `--force` runs them regardless. `env` sets \
             variables for the command and its `login` — the command's environment, \
             not a presentation — and `${workspace}` in a value is the workspace \
             root, so `env = {\"AWS_CONFIG_FILE\": \"${workspace}/aws/config\"}` points \
             the CLI at a config the repository commits. `PATH` is refused: the probe \
             looks the program up on this host's. A command that writes files is a \
             target, not a source — there is deliberately no way to name output files \
             here.",
            |args| {
                let run = positional_strings(args, "exec", "`run`")?;
                let mut out = HashMap::from([
                    ("kind".to_string(), s("exec")),
                    (
                        "run".to_string(),
                        Value::List(run.into_iter().map(Value::String).collect()),
                    ),
                ]);
                for k in ["fields", "expires", "login", "runner", "env"] {
                    if let Some(v) = args.named.get(k)
                        && !matches!(v, Value::Null())
                    {
                        out.insert(k.to_string(), v.clone());
                    }
                }
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "passthrough",
            vec![],
            vec![
                Param::optional("paths", str_map(), Value::Null()),
                Param::optional("env", str_map(), Value::Null()),
                Param::optional("login", ParamType::list(strs()), Value::Null()),
            ],
            "A source exposing host files or directories **in place** — nothing is \
             copied into the credential store. Probes that every path exists. Each is \
             reachable as `${file:<name>}`. `env` is a shorthand for the presentation, \
             which is what a passthrough almost always needs: \
             `passthrough(paths = {\"config\": \"~/.config/gcloud\"}, env = \
             {\"CLOUDSDK_CONFIG\": \"${file:config}\"})`. No product names: the author \
             says which path.",
            |args| {
                let Some(paths) = args
                    .named
                    .get("paths")
                    .filter(|v| !matches!(v, Value::Null()))
                else {
                    anyhow::bail!(
                        "heph.auth.passthrough: `paths` is required — heph exposes the host files \
                         you name and takes no view about which product wrote them"
                    )
                };
                let mut out = HashMap::from([
                    ("kind".to_string(), s("passthrough")),
                    ("paths".to_string(), paths.clone()),
                ]);
                if let Some(v) = args.named.get("login")
                    && !matches!(v, Value::Null())
                {
                    out.insert("login".to_string(), v.clone());
                }
                apply_common(&mut out, args);
                // `env =` folds into the presentation, and must not silently
                // overwrite an explicit `present =`.
                if let Some(env) = args
                    .named
                    .get("env")
                    .filter(|v| !matches!(v, Value::Null()))
                {
                    if out.contains_key("present") {
                        anyhow::bail!(
                            "heph.auth.passthrough: pass either `env` (the shorthand) or \
                             `present` (the full presentation), not both"
                        );
                    }
                    out.insert("present".to_string(), map(vec![("env", env.clone())]));
                }
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "oidc",
            // `""` is listed because the body takes it for the default — the
            // schema says what the call accepts, not only what is documented.
            vec![Param::optional(
                "provider",
                ParamType::union(vec![oidc_provider_ty(), ParamType::literal("")]),
                s("github_actions"),
            )],
            vec![Param::optional(
                "audience",
                ParamType::String,
                Value::Null(),
            )],
            "A source minting a workload-identity token from the CI provider heph \
             detects. Probes that the provider is present — on a laptop that probe \
             fails cleanly, which is what lets this sit above the vendor-CLI source in \
             a chain that serves both. Yields `${id_token}`. `provider` is \
             `github_actions` or `generic`.",
            |args| {
                let provider = match args.positional.first() {
                    Some(Value::String(p)) if !p.is_empty() => p.clone(),
                    _ => "github_actions".to_string(),
                };
                let mut out = HashMap::from([
                    ("kind".to_string(), s("oidc")),
                    ("provider".to_string(), s(provider)),
                ]);
                if let Some(a) = opt_str(args, "audience") {
                    out.insert("audience".to_string(), s(a));
                }
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        def(
            "gcp_workload_identity",
            vec![Param::required("provider", ParamType::String)],
            {
                // `present` is the point of this function, so it is not offered.
                let mut named: Vec<Param> = common_source_params()
                    .into_iter()
                    .filter(|p| p.name != "present")
                    .collect();
                named.push(Param::optional(
                    "service_account",
                    ParamType::String,
                    Value::Null(),
                ));
                named.push(Param::optional(
                    "ci",
                    oidc_provider_ty(),
                    s("github_actions"),
                ));
                named
            },
            source_ty(),
            "Google **workload identity federation** from CI, as one source: the same \
             inputs `google-github-actions/auth` takes. `provider` is the provider's \
             resource name (`projects/<number>/locations/global/workloadIdentityPools/\
             <pool>/providers/<provider>`); heph mints the CI's OIDC token for \
             `https://iam.googleapis.com/<provider>` and presents it for \
             `//iam.googleapis.com/<provider>`, so neither audience is written by hand. \
             `service_account` is the account to impersonate, if any. `ci` is \
             `heph.auth.oidc`'s `provider`: where the token is minted. Expands to \
             `heph.auth.oidc(ci, audience = …, present = heph.auth.gcp(audience = …, \
             impersonate = service_account))`, so the token refreshes for the whole run.",
            |args| {
                let provider = match args.positional.first() {
                    Some(Value::String(p)) => p.clone(),
                    _ => anyhow::bail!(
                        "heph.auth.gcp_workload_identity: `provider` is required and must be a \
                         string"
                    ),
                };
                let (oidc_audience, sts_audience) = gcp_wif_audiences(&provider)?;
                let impersonate = opt_str(args, "service_account");
                if let Some(sa) = &impersonate
                    && !is_service_account(sa)
                {
                    anyhow::bail!(
                        "heph.auth.gcp_workload_identity: `service_account` must be an email \
                         (name@project.iam.gserviceaccount.com), got {sa:?}"
                    );
                }
                // Checked here as well as by the signature: a plugin calling
                // through `FunctionRegistry::call` is not held to it.
                let ci = opt_str(args, "ci").unwrap_or_else(|| "github_actions".to_string());
                if !OIDC_PROVIDERS.contains(&ci.as_str()) {
                    anyhow::bail!(
                        "heph.auth.gcp_workload_identity: `ci` must be one of {OIDC_PROVIDERS:?}, \
                         got {ci:?}"
                    );
                }
                let mut out = HashMap::from([
                    ("kind".to_string(), s("oidc")),
                    ("provider".to_string(), s(ci)),
                    ("audience".to_string(), s(oidc_audience)),
                ]);
                apply_common(&mut out, args);
                // After `apply_common`, so a `present` passed by a caller the
                // signature does not hold (a plugin, through the registry)
                // cannot replace the one derived here.
                out.insert("present".to_string(), gcp_helper(sts_audience, impersonate));
                Ok(Value::Map(out))
            },
        ),
        // ---- presentation presets ----
        present_def(
            "aws_process",
            vec![],
            aws_profile_params(),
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
            |args| {
                let mut helper = vec![("dialect", s("aws"))];
                helper.extend(aws_profile_fields(args));
                Ok(map(vec![("helper", map(helper))]))
            },
        ),
        present_def(
            "aws_web_identity",
            vec![],
            {
                let mut p = vec![
                    Param::required("role", ParamType::String),
                    Param::optional("session_name", ParamType::String, s("heph")),
                ];
                p.extend(aws_profile_params());
                p
            },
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
             the same profile as its `aws_process(profile = …)` laptop half.",
            |args| {
                let role = req_str(args, "role", "aws_web_identity")?;
                let session = opt_str(args, "session_name").unwrap_or_else(|| "heph".to_string());
                let token = ("files", map(vec![("token", s("${id_token}"))]));
                if opt_str(args, "profile").is_some() {
                    let mut helper = vec![
                        ("dialect", s("aws")),
                        ("role", s(role)),
                        ("session_name", s(session)),
                    ];
                    helper.extend(aws_profile_fields(args));
                    return Ok(map(vec![token, ("helper", map(helper))]));
                }
                if matches!(args.named.get("default"), Some(Value::Bool(true))) {
                    anyhow::bail!(
                        "heph.auth.aws_web_identity: `default = True` needs a `profile` — \
                         without one the role is presented through the environment, which \
                         every tool already uses"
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
            },
        ),
        present_def(
            "gcp",
            vec![],
            vec![
                Param::required("audience", ParamType::String),
                Param::optional("impersonate", ParamType::String, Value::Null()),
            ],
            "Present an OIDC token as Google **workload identity federation**: an \
             `external_account` document whose `credential_source.executable` calls \
             back into heph, pointed at by both `GOOGLE_APPLICATION_CREDENTIALS` and \
             `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, plus \
             `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1`. Setting the override as well \
             as the ADC variable is what collapses gcloud's two independent logins into \
             one credential. The SDK asks heph for a subject token on every exchange, so \
             a target that outlives the token keeps working. `audience` is the full \
             pool-provider audience (`//iam.googleapis.com/projects/…`); pass \
             `impersonate` when the service does not accept a federated identity \
             directly — Cloud Run, kubectl from inside GKE and HCP Terraform all \
             require it. `heph.auth.gcp_workload_identity` writes the whole source \
             from the provider's resource name.",
            |args| {
                let audience = req_str(args, "audience", "gcp")?;
                Ok(gcp_helper(audience, opt_str(args, "impersonate")))
            },
        ),
        present_def(
            "azure_workload",
            vec![],
            vec![
                Param::required("client_id", ParamType::String),
                Param::required("tenant_id", ParamType::String),
            ],
            "Present an OIDC token as an Azure **federated credential**: a `0600` \
             token file plus `AZURE_FEDERATED_TOKEN_FILE`, `AZURE_CLIENT_ID` and \
             `AZURE_TENANT_ID`. Azure has no generic token-process credential, so this \
             is the only file-shaped door — the SDKs re-read the file on a timer but \
             never re-mint, which is why a build outliving the token needs heph to \
             rotate it.",
            |args| {
                let client_id = req_str(args, "client_id", "azure_workload")?;
                let tenant_id = req_str(args, "tenant_id", "azure_workload")?;
                Ok(map(vec![
                    ("files", map(vec![("token", s("${id_token}"))])),
                    (
                        "env",
                        map(vec![
                            ("AZURE_FEDERATED_TOKEN_FILE", s("${file:token}")),
                            ("AZURE_CLIENT_ID", s(client_id)),
                            ("AZURE_TENANT_ID", s(tenant_id)),
                        ]),
                    ),
                ]))
            },
        ),
        present_def(
            "github",
            vec![],
            vec![Param::optional("hosts", strs(), s("github.com"))],
            "Present a GitHub token as both `GH_TOKEN` and a git credential helper, so \
             `gh`, `git` and `go mod download` over HTTPS all authenticate without any \
             further wiring. The git half is what gives private Go modules a credential \
             path at all.",
            |args| {
                let hosts = match args.named.get("hosts") {
                    Some(v) if !matches!(v, Value::Null()) => super::present::strings(v, "hosts")?,
                    _ => vec!["github.com".to_string()],
                };
                Ok(map(vec![
                    ("env", map(vec![("GH_TOKEN", s("${token}"))])),
                    (
                        "helper",
                        map(vec![
                            ("dialect", s("git")),
                            (
                                "hosts",
                                Value::List(hosts.into_iter().map(Value::String).collect()),
                            ),
                        ]),
                    ),
                ]))
            },
        ),
        present_def(
            "docker",
            vec![Param::required("registries", strs())],
            vec![],
            "Present the credential through the **Docker credential-helper** protocol: \
             heph writes a `DOCKER_CONFIG` directory whose `credHelpers` names each \
             registry, and prepends the directory holding a `docker-credential-heph` \
             shim to `PATH`. This is the only presentation that touches `PATH`, because \
             Docker resolves a helper by executable name.",
            |args| {
                let registries = positional_strings(args, "docker", "`registries`")?;
                Ok(map(vec![(
                    "helper",
                    map(vec![
                        ("dialect", s("docker")),
                        (
                            "registries",
                            Value::List(registries.into_iter().map(Value::String).collect()),
                        ),
                    ]),
                )]))
            },
        ),
        present_def(
            "git",
            vec![Param::required("hosts", strs())],
            vec![],
            "Present the credential through the **git credential-helper** protocol, \
             injected via `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` / \
             `GIT_CONFIG_VALUE_n`. No gitconfig is written and the developer's own is \
             never touched.",
            |args| {
                let hosts = positional_strings(args, "git", "`hosts`")?;
                Ok(map(vec![(
                    "helper",
                    map(vec![
                        ("dialect", s("git")),
                        (
                            "hosts",
                            Value::List(hosts.into_iter().map(Value::String).collect()),
                        ),
                    ]),
                )]))
            },
        ),
        present_def(
            "netrc",
            vec![Param::required("machines", strs())],
            vec![
                Param::optional("login", ParamType::String, s("${username}")),
                Param::optional("password", ParamType::String, s("${token}")),
            ],
            "Present the credential as a `0600` netrc file plus `NETRC` pointing at \
             it. The fallback of last resort: no callback and no expiry field, so it is \
             a snapshot. It is here because Go's module fetch over HTTPS honours it, \
             and private Go modules otherwise have no credential path at all. It is \
             also what `http_fetch` reads: the entry naming the URL's host is sent as \
             basic auth.",
            |args| {
                let machines = positional_strings(args, "netrc", "`machines`")?;
                let login = opt_str(args, "login").unwrap_or_else(|| "${username}".to_string());
                let password = opt_str(args, "password").unwrap_or_else(|| "${token}".to_string());
                let body = machines
                    .iter()
                    .map(|m| format!("machine {m} login {login} password {password}\n"))
                    .collect::<String>();
                Ok(map(vec![
                    ("files", map(vec![("netrc", s(body))])),
                    ("env", map(vec![("NETRC", s("${file:netrc}"))])),
                ]))
            },
        ),
    ]
}

/// The presentation `heph.auth.gcp` and `heph.auth.gcp_workload_identity`
/// expand to: the `gcp` helper.
///
/// The executable-sourced `external_account` form, not the file-sourced one: a
/// file holds the token heph minted when the run started, and a Google SDK
/// exchanges it again whenever its access token lapses (hourly). A CI OIDC
/// token lives minutes, so a long `terraform apply` failed partway through. The
/// helper answers each exchange with a fresh token (see `OidcRefresh` in the
/// engine).
fn gcp_helper(audience: String, impersonate: Option<String>) -> Value {
    let mut helper = vec![("dialect", s("gcp")), ("audience", s(audience))];
    if let Some(sa) = impersonate {
        helper.push(("impersonate", s(sa)));
    }
    map(vec![("helper", map(helper))])
}

/// `heph.auth.gcp_workload_identity`'s two audiences, from the provider's
/// resource name `projects/<n>/locations/<l>/workloadIdentityPools/<p>/providers/<id>`.
///
/// One fact written twice in two spellings: the OIDC token is minted for
/// `https://iam.googleapis.com/<provider>` (the provider's default allowed
/// audience) and exchanged at STS for `//iam.googleapis.com/<provider>`. An
/// author who wrote both by hand had to know which went where, and a mistake
/// is an `invalid_grant` from inside Google's SDK.
///
/// Returns `(oidc audience, sts audience)`.
fn gcp_wif_audiences(provider: &str) -> anyhow::Result<(String, String)> {
    const FORM: &str =
        "projects/<number>/locations/global/workloadIdentityPools/<pool>/providers/<provider>";
    for prefix in ["//iam.googleapis.com/", "https://iam.googleapis.com/"] {
        if provider.starts_with(prefix) {
            anyhow::bail!(
                "heph.auth.gcp_workload_identity: `provider` is the resource name ({FORM}), \
                 without {prefix:?} — heph derives both audiences from it"
            );
        }
    }
    let parts: Vec<&str> = provider.split('/').collect();
    let shaped = matches!(
        parts.as_slice(),
        ["projects", project, "locations", location, "workloadIdentityPools", pool, "providers", id]
            if [project, location, pool, id].iter().all(|seg| is_resource_id(seg))
    );
    if !shaped {
        anyhow::bail!(
            "heph.auth.gcp_workload_identity: `provider` must be {FORM}, got {provider:?} — \
             the value `google-github-actions/auth` takes as `workload_identity_provider`"
        );
    }
    Ok((
        format!("https://iam.googleapis.com/{provider}"),
        format!("//iam.googleapis.com/{provider}"),
    ))
}

/// One segment of a GCP resource name: `[a-z0-9-]+`. Project ids and numbers,
/// pool and provider ids, and `global` are all lowercase letters, digits and
/// hyphens, and nothing in that set changes the URL the segment is put in (no
/// `.`/`..` path segment, no `?`, no `/`).
fn is_resource_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A service-account email, which lands in the impersonation URL's path:
/// `<name>@<domain>`, the name a resource id, the domain dot-separated labels
/// each a resource id (`project.iam.gserviceaccount.com`), so neither half can
/// be `.` or `..`.
fn is_service_account(sa: &str) -> bool {
    sa.split_once('@').is_some_and(|(name, domain)| {
        is_resource_id(name) && domain.contains('.') && domain.split('.').all(is_resource_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugincredential::present::Presentation;
    use crate::plugincredential::source::SourceDecl;

    /// One case: the function name, its positionals, and its named arguments.
    type Case = (&'static str, Vec<Value>, Vec<(&'static str, Value)>);

    fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> anyhow::Result<Value> {
        let defs = definitions();
        let d = defs
            .iter()
            .find(|d| d.name == name)
            .ok_or_else(|| anyhow::anyhow!("no such function {name}"))?;
        let args = FnArgs {
            positional,
            named: named
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        };
        let f = d.func.clone();
        futures::executor::block_on(async move {
            f.call(
                &FnCallContext {
                    pkg: "auth",
                    root: std::path::Path::new("/ws"),
                },
                args,
            )
            .await
            // These functions are pure and never declare; `into_value_only`
            // says so, and fails the test rather than hiding it if one does.
            .and_then(FnOutcome::into_value_only)
        })
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }
    fn list(vs: &[&str]) -> Value {
        Value::List(vs.iter().map(|v| s(v)).collect())
    }

    /// The claim worth being able to check: a preset returns a dict the author
    /// could have written, so every one of them must parse as the primitive it
    /// stands for.
    #[test]
    fn every_source_preset_parses_as_a_source() {
        let cases: Vec<Case> = vec![
            (
                "env",
                vec![list(&["GITHUB_TOKEN"])],
                vec![("when", s("ci"))],
            ),
            (
                "file",
                vec![s("~/.config/svc/creds.json")],
                vec![
                    (
                        "fields",
                        Value::Map(
                            [("token".to_string(), s("access_token"))]
                                .into_iter()
                                .collect(),
                        ),
                    ),
                    ("expires", s("expires_at")),
                ],
            ),
            (
                "exec",
                vec![list(&["vault", "read", "-format=json", "secret/cf"])],
                vec![
                    ("login", Value::List(vec![list(&["vault", "login"])])),
                    ("runner", s("//tools/devenv:runner")),
                    ("credentials", s("//auth:vault")),
                ],
            ),
            (
                "passthrough",
                vec![],
                vec![
                    (
                        "paths",
                        Value::Map(
                            [("config".to_string(), s("~/.config/gcloud"))]
                                .into_iter()
                                .collect(),
                        ),
                    ),
                    (
                        "env",
                        Value::Map(
                            [("CLOUDSDK_CONFIG".to_string(), s("${file:config}"))]
                                .into_iter()
                                .collect(),
                        ),
                    ),
                ],
            ),
            (
                "oidc",
                vec![s("github_actions")],
                vec![("audience", s("sts.amazonaws.com"))],
            ),
            (
                "exec",
                vec![s("gh-token")],
                vec![("login", list(&["gh", "auth", "login"]))],
            ),
            (
                "gcp_workload_identity",
                vec![s(WIF_PROVIDER)],
                vec![
                    (
                        "service_account",
                        s("deployer@acme.iam.gserviceaccount.com"),
                    ),
                    ("when", s("ci")),
                ],
            ),
            ("gcp_workload_identity", vec![s(WIF_PROVIDER)], vec![]),
        ];
        for (name, positional, named) in cases {
            let v = call(name, positional, &named).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            SourceDecl::parse(&v).unwrap_or_else(|e| panic!("{name} does not parse: {e:#}"));
            // The return value is checked against `source_ty` at the call, so
            // a dict the parser takes must match it too.
            assert!(
                source_ty().matches(&v),
                "{name} returns {v:?}, outside its declared type {}",
                source_ty().render()
            );
        }
    }

    fn field_ty(ty: &ParamType, name: &str) -> ParamType {
        let ParamType::Struct(fields) = ty else {
            panic!("not a struct: {}", ty.render());
        };
        fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no field {name}"))
            .ty
            .clone()
    }

    /// The closed sets are typed as such, from the lists the parsers check, so
    /// the LSP flags a typo and never a value the parser takes.
    #[test]
    fn closed_string_sets_are_the_literals_the_parsers_accept() {
        let dialect_names = ["aws", "gcp", "docker", "git", "kubernetes"];
        let dialects = ParamType::one_of(dialect_names);
        let source = source_ty();
        assert_eq!(
            field_ty(&source, "kind"),
            ParamType::one_of(["env", "file", "exec", "passthrough", "oidc"])
        );
        assert_eq!(
            field_ty(&source, "provider"),
            ParamType::one_of(["github_actions", "generic"])
        );
        // A dialect name or the dict: the names splice into the union flat,
        // the dict is its last member.
        let helper = field_ty(&presentation_ty(), "helper");
        assert_eq!(helper.literals(), dialect_names);
        let ParamType::Union(members) = &helper else {
            panic!("helper is a dialect or a dict: {}", helper.render());
        };
        let dict = members.last().expect("helper has members");
        assert_eq!(field_ty(dict, "dialect"), dialects);

        let defs = definitions();
        let oidc = defs.iter().find(|d| d.name == "oidc").expect("oidc");
        let provider = &oidc.signature.positional[0].ty;
        for ok in ["github_actions", "generic", ""] {
            assert!(provider.matches(&s(ok)), "{ok:?} is accepted by the call");
            call("oidc", vec![s(ok)], &[]).unwrap_or_else(|e| panic!("{ok:?}: {e:#}"));
        }
        assert!(!provider.matches(&s("github")));
    }

    /// Hand-written source dicts in each shape the parser takes match the
    /// schema the `sources` field and the LSP use.
    #[test]
    fn source_shapes_the_parser_accepts_match_the_schema() {
        let m = |pairs: Vec<(&str, Value)>| {
            Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let cases = vec![
            m(vec![("kind", s("env")), ("names", s("TOKEN"))]),
            m(vec![("kind", s("exec")), ("run", s("gh-token"))]),
            m(vec![
                ("kind", s("exec")),
                ("run", list(&["gh", "auth", "token"])),
                ("login", Value::List(vec![s("gh-login"), list(&["a", "b"])])),
            ]),
            m(vec![
                ("kind", s("oidc")),
                ("provider", s("generic")),
                (
                    "present",
                    m(vec![(
                        "helper",
                        m(vec![("dialect", s("docker")), ("registries", s("ghcr.io"))]),
                    )]),
                ),
            ]),
            m(vec![
                ("kind", s("env")),
                ("names", s("T")),
                ("present", m(vec![("helper", s("aws"))])),
            ]),
            // A bare target address: the producer form.
            s("//auth:vault"),
        ];
        let entry = source_entry_ty();
        for v in cases {
            SourceDecl::parse(&v).unwrap_or_else(|e| panic!("{v:?} does not parse: {e:#}"));
            assert!(entry.matches(&v), "{v:?} parses but the schema refuses it");
        }
        // And the other direction, for the enums: a near-miss is refused by both.
        let typo = m(vec![("kind", s("execs")), ("run", s("x"))]);
        SourceDecl::parse(&typo).expect_err("unknown kind");
        assert!(!entry.matches(&typo));
        // Neither shape: refused by both.
        SourceDecl::parse(&Value::Int(1)).expect_err("an int is no source");
        assert!(!entry.matches(&Value::Int(1)));
    }

    /// `Presentation`'s own schema says what `parse_helper` takes, string form
    /// included — the same type the presets' return value is checked against.
    #[test]
    fn presentation_helper_field_schema_includes_the_dialect_name_form() {
        let schema = Presentation::spec_param_type();
        let rendered = schema.render();
        assert!(rendered.contains("\"kubernetes\""), "{rendered}");
        assert!(rendered.contains("registries"), "{rendered}");
    }

    /// `helper_ty`'s dict form lists exactly `Helper`'s fields (the keys its
    /// derive parses, read off its serialized form), so neither can gain a key
    /// the other lacks.
    #[test]
    fn helper_ty_dict_lists_exactly_helpers_fields() {
        use crate::plugincredential::present::Helper;
        let ParamType::Union(members) = helper_ty() else {
            panic!("helper is a dialect or a dict");
        };
        // The dialect names splice in flat; the dict form is the last member.
        let Some(ParamType::Struct(fields)) = members.last() else {
            panic!("the dict form is a struct");
        };
        let mut schema: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        schema.sort_unstable();
        // Every field set: the AWS ones are skipped when unset, so that a
        // declaration using none of them keeps its resolution key.
        let every = Helper {
            profile: Some("p".to_string()),
            default: true,
            role: Some(hplugin::driver::Deferred::new("r")),
            session_name: Some("s".to_string()),
            ..Helper::default()
        };
        let serde_json::Value::Object(helper) =
            serde_json::to_value(every).expect("serialize Helper")
        else {
            panic!("Helper serializes to an object");
        };
        let mut parsed: Vec<&str> = helper.keys().map(String::as_str).collect();
        parsed.sort_unstable();
        assert_eq!(schema, parsed);
    }

    #[test]
    fn every_presentation_preset_parses_as_a_presentation() {
        let cases: Vec<Case> = vec![
            ("aws_process", vec![], vec![]),
            ("aws_process", vec![], vec![("profile", s("ecr"))]),
            (
                "aws_process",
                vec![],
                vec![("profile", s("ecr")), ("default", Value::Bool(true))],
            ),
            (
                "aws_web_identity",
                vec![],
                vec![("role", s("arn:aws:iam::123:role/deployer"))],
            ),
            (
                "aws_web_identity",
                vec![],
                vec![
                    ("role", s("arn:aws:iam::123:role/deployer")),
                    ("profile", s("ecr")),
                    ("default", Value::Bool(true)),
                ],
            ),
            (
                "gcp",
                vec![],
                vec![
                    ("audience", s("//iam.googleapis.com/projects/1/x")),
                    ("impersonate", s("d@p.iam.gserviceaccount.com")),
                ],
            ),
            (
                "azure_workload",
                vec![],
                vec![("client_id", s("c")), ("tenant_id", s("t"))],
            ),
            ("github", vec![], vec![]),
            ("docker", vec![list(&["ghcr.io"])], vec![]),
            ("git", vec![list(&["git.corp.example"])], vec![]),
            ("netrc", vec![list(&["artifacts.corp"])], vec![]),
        ];
        for (name, positional, named) in cases {
            let v = call(name, positional, &named).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            Presentation::parse(&v).unwrap_or_else(|e| panic!("{name} does not parse: {e:#}"));
            assert!(
                presentation_ty().matches(&v),
                "{name} returns {v:?}, outside its declared type"
            );
        }
    }

    #[test]
    fn aws_web_identity_is_a_token_file_and_three_variables() {
        let v = call(
            "aws_web_identity",
            vec![],
            &[("role", s("arn:aws:iam::123:role/deployer"))],
        )
        .expect("call");
        let p = Presentation::parse(&v).expect("parse");
        assert_eq!(p.files.get("token").map(|d| d.raw()), Some("${id_token}"));
        assert_eq!(
            p.env.get("AWS_WEB_IDENTITY_TOKEN_FILE").map(|d| d.raw()),
            Some("${file:token}")
        );
        assert_eq!(
            p.env.get("AWS_ROLE_ARN").map(|d| d.raw()),
            Some("arn:aws:iam::123:role/deployer")
        );
        assert_eq!(
            p.env.get("AWS_ROLE_SESSION_NAME").map(|d| d.raw()),
            Some("heph")
        );
        assert!(p.helper.is_none(), "web identity is not a callback");
    }

    /// With a `profile`, the role moves out of the environment and into the
    /// target's one AWS config: three variables can name one role per target,
    /// a profile section one role per profile.
    #[test]
    fn aws_web_identity_with_a_profile_is_a_section_not_three_variables() {
        let v = call(
            "aws_web_identity",
            vec![],
            &[
                ("role", s("arn:aws:iam::123:role/deployer")),
                ("profile", s("ecr")),
                ("session_name", s("ci")),
            ],
        )
        .expect("call");
        let p = Presentation::parse(&v).expect("parse");
        assert_eq!(p.files.get("token").map(|d| d.raw()), Some("${id_token}"));
        assert!(p.env.is_empty(), "no AWS_* variable may claim the target");
        let h = p.helper.expect("an aws helper");
        assert_eq!(h.dialect, Some(Dialect::Aws));
        assert_eq!(h.profile.as_deref(), Some("ecr"));
        assert_eq!(
            h.role.as_ref().map(|r| r.raw()),
            Some("arn:aws:iam::123:role/deployer")
        );
        assert_eq!(h.session_name.as_deref(), Some("ci"));
        assert!(!h.default);

        // `default` alone is the environment form already, so it is refused
        // rather than silently ignored.
        let err = call(
            "aws_web_identity",
            vec![],
            &[
                ("role", s("arn:aws:iam::123:role/deployer")),
                ("default", Value::Bool(true)),
            ],
        )
        .expect_err("default without a profile");
        assert!(format!("{err:#}").contains("needs a `profile`"), "{err:#}");
    }

    #[test]
    fn aws_process_with_a_profile_names_it_on_the_helper() {
        let p = Presentation::parse(
            &call(
                "aws_process",
                vec![],
                &[("profile", s("ecr")), ("default", Value::Bool(true))],
            )
            .expect("call"),
        )
        .expect("parse");
        let h = p.helper.expect("an aws helper");
        assert_eq!(h.aws_profiles().collect::<Vec<_>>(), ["ecr", "default"]);
        assert!(h.role.is_none(), "a callback, not a web identity");
    }

    const WIF_PROVIDER: &str =
        "projects/123456/locations/global/workloadIdentityPools/github/providers/acme";

    /// `heph.auth.gcp` is the helper, not a file holding the token minted at
    /// the start of the run: a Google SDK exchanges the subject token again
    /// whenever its access token lapses, long after a CI OIDC token has.
    #[test]
    fn gcp_presents_through_the_refreshing_helper() {
        let v = call(
            "gcp",
            vec![],
            &[
                ("audience", s("//iam.googleapis.com/x")),
                ("impersonate", s("sa@p.iam.gserviceaccount.com")),
            ],
        )
        .expect("call");
        let p = Presentation::parse(&v).expect("parse");
        let h = p.helper.as_ref().expect("a helper");
        assert_eq!(h.dialect().expect("dialect"), Dialect::Gcp);
        assert_eq!(h.audience.as_deref(), Some("//iam.googleapis.com/x"));
        assert_eq!(
            h.impersonate.as_deref(),
            Some("sa@p.iam.gserviceaccount.com")
        );
        assert!(p.files.is_empty(), "no static token file: {v:?}");

        // Absent without `impersonate`: adding it would change which identity
        // the credential ends up being.
        let v = call("gcp", vec![], &[("audience", s("//a"))]).expect("call");
        let p = Presentation::parse(&v).expect("parse");
        assert_eq!(p.helper.as_ref().and_then(|h| h.impersonate.as_ref()), None);
    }

    /// Both audiences come from the one resource name, each in the spelling
    /// its consumer wants: GitHub mints for the `https:` one, STS exchanges
    /// for the `//` one.
    #[test]
    fn gcp_workload_identity_derives_both_audiences_from_the_provider() {
        let v = call(
            "gcp_workload_identity",
            vec![s(WIF_PROVIDER)],
            &[(
                "service_account",
                s("deployer@acme.iam.gserviceaccount.com"),
            )],
        )
        .expect("call");
        let src = SourceDecl::parse(&v).expect("parse");
        let super::super::source::SourceKind::Oidc { provider, audience } = &src.kind else {
            panic!("an oidc source: {v:?}");
        };
        assert_eq!(provider, "github_actions");
        assert_eq!(
            audience,
            &format!("https://iam.googleapis.com/{WIF_PROVIDER}")
        );
        let present = src.present.as_ref().expect("a presentation");
        let h = present.helper.as_ref().expect("the gcp helper");
        assert_eq!(h.dialect().expect("dialect"), Dialect::Gcp);
        assert_eq!(
            h.audience.as_deref(),
            Some(format!("//iam.googleapis.com/{WIF_PROVIDER}").as_str())
        );
        assert_eq!(
            h.impersonate.as_deref(),
            Some("deployer@acme.iam.gserviceaccount.com")
        );

        let generic = call(
            "gcp_workload_identity",
            vec![s(WIF_PROVIDER)],
            &[("ci", s("generic"))],
        )
        .expect("call");
        let src = SourceDecl::parse(&generic).expect("parse");
        assert_eq!(src.label(), "oidc(generic)");
    }

    /// The near misses an author is likely to paste, each refused at BUILD
    /// evaluation rather than as an `invalid_grant` from STS.
    #[test]
    fn gcp_workload_identity_refuses_a_provider_that_is_not_a_resource_name() {
        let bad = [
            // An audience, in either spelling, instead of the resource name.
            format!("//iam.googleapis.com/{WIF_PROVIDER}"),
            format!("https://iam.googleapis.com/{WIF_PROVIDER}"),
            // The pool without its provider, and a trailing slash.
            "projects/1/locations/global/workloadIdentityPools/github".to_string(),
            format!("{WIF_PROVIDER}/"),
            // A wrong collection name, an empty segment, one segment too many.
            "projects/1/locations/global/workloadPools/github/providers/acme".to_string(),
            "projects//locations/global/workloadIdentityPools/github/providers/acme".to_string(),
            format!("{WIF_PROVIDER}/extra"),
            // Something that would change the URL it is put in.
            "projects/1/locations/global/workloadIdentityPools/gh/providers/a?x=1".to_string(),
            "projects/1/locations/global/workloadIdentityPools/gh/providers/a b".to_string(),
            "projects/1/locations/global/workloadIdentityPools/gh/providers/é".to_string(),
            // Path segments a URL normalizer would collapse, and uppercase,
            // which no GCP id contains.
            "projects/./locations/global/workloadIdentityPools/gh/providers/acme".to_string(),
            "projects/1/locations/global/workloadIdentityPools/../providers/acme".to_string(),
            "projects/1/locations/global/workloadIdentityPools/gh/providers/..".to_string(),
            "projects/1/locations/global/workloadIdentityPools/gh/providers/a.b".to_string(),
            "projects/1/locations/Global/workloadIdentityPools/gh/providers/acme".to_string(),
            "projects/1/locations/global/workloadIdentityPools/GH/providers/acme".to_string(),
            "projects/1/locations/global/workloadIdentityPools/gh/providers/a_b".to_string(),
            // A deferred value: an audience selects the token, so it is hashed.
            "${read://infra:wif}".to_string(),
            String::new(),
        ];
        for p in bad {
            let err = call("gcp_workload_identity", vec![s(&p)], &[])
                .expect_err(&format!("{p:?} must be refused"));
            assert!(format!("{err:#}").contains("provider"), "{p:?}: {err:#}");
        }

        for sa in [
            "deployer",
            "a/b@p.iam",
            "@p",
            "d@",
            "d@p/x",
            // No dot in the domain, and `.`/`..` on either side.
            "d@p",
            "..@p.iam.gserviceaccount.com",
            ".@p.iam.gserviceaccount.com",
            "d@..",
            "d@p..iam.gserviceaccount.com",
            "d@.p.iam.gserviceaccount.com",
            // Uppercase, which no GCP id contains.
            "Deployer@p.iam.gserviceaccount.com",
            "d@P.iam.gserviceaccount.com",
        ] {
            call(
                "gcp_workload_identity",
                vec![s(WIF_PROVIDER)],
                &[("service_account", s(sa))],
            )
            .expect_err(&format!("{sa:?} must be refused"));
        }
        for sa in [
            "deployer@acme.iam.gserviceaccount.com",
            "d-1@my-project-42.iam.gserviceaccount.com",
        ] {
            call(
                "gcp_workload_identity",
                vec![s(WIF_PROVIDER)],
                &[("service_account", s(sa))],
            )
            .unwrap_or_else(|e| panic!("{sa:?} must be accepted: {e:#}"));
        }
    }

    /// The signature holds a BUILD file to `ci` in [`OIDC_PROVIDERS`] and
    /// offers no `present`; a plugin calling through the registry is held to
    /// neither, so the body enforces both.
    #[test]
    fn gcp_workload_identity_holds_a_registry_caller_to_its_signature() {
        let err = call(
            "gcp_workload_identity",
            vec![s(WIF_PROVIDER)],
            &[("ci", s("gitlab"))],
        )
        .expect_err("an unknown ci");
        assert!(format!("{err:#}").contains("`ci`"), "{err:#}");

        let v = call(
            "gcp_workload_identity",
            vec![s(WIF_PROVIDER)],
            &[(
                "present",
                map(vec![("env", map(vec![("X", s("${id_token}"))]))]),
            )],
        )
        .expect("call");
        let src = SourceDecl::parse(&v).expect("parse");
        let present = src.present.as_ref().expect("a presentation");
        assert!(present.env.is_empty(), "the caller's `present` won: {v:?}");
        assert_eq!(
            present
                .helper
                .as_ref()
                .map(|h| h.dialect().expect("dialect")),
            Some(Dialect::Gcp)
        );
    }

    #[test]
    fn the_netrc_body_is_one_line_per_machine() {
        let v = call("netrc", vec![list(&["a.corp", "b.corp"])], &[]).expect("call");
        let p = Presentation::parse(&v).expect("parse");
        assert_eq!(
            p.files.get("netrc").map(|d| d.raw()),
            Some(
                "machine a.corp login ${username} password ${token}\nmachine b.corp login ${username} password ${token}\n"
            )
        );
    }

    #[test]
    fn a_missing_required_argument_fails_at_build_evaluation() {
        let err = call("aws_web_identity", vec![], &[]).expect_err("must fail");
        assert!(format!("{err:#}").contains("`role` is required"), "{err:#}");
    }

    #[test]
    fn passthrough_refuses_both_shorthand_and_full_presentation() {
        let err = call(
            "passthrough",
            vec![],
            &[
                (
                    "paths",
                    Value::Map([("c".to_string(), s("~/.aws"))].into_iter().collect()),
                ),
                (
                    "env",
                    Value::Map([("A".to_string(), s("${file:c}"))].into_iter().collect()),
                ),
                (
                    "present",
                    Value::Map(
                        [(
                            "env".to_string(),
                            Value::Map([("B".to_string(), s("${file:c}"))].into_iter().collect()),
                        )]
                        .into_iter()
                        .collect(),
                    ),
                ),
            ],
        )
        .expect_err("must fail");
        assert!(format!("{err:#}").contains("not both"), "{err:#}");
    }

    #[test]
    fn there_is_no_source_preset_for_any_product() {
        let names: Vec<&str> = definitions()
            .iter()
            .map(|d| d.name.clone())
            .map(|n| Box::leak(n.into_boxed_str()) as &str)
            .collect();
        for banned in ["vault", "op", "onepassword", "aws_sso", "gcloud", "az"] {
            assert!(
                !names.contains(&banned),
                "`heph.auth.{banned}` must not exist: a source preset is a workflow frozen into a \
                 plugin, and the list has no end"
            );
        }
    }

    #[test]
    fn every_function_is_documented() {
        for d in definitions() {
            assert!(!d.doc.is_empty(), "heph.auth.{} has no doc", d.name);
        }
    }
}
