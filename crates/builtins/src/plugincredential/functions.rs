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

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::credential::source::MaterialKind;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionSlot, PluginFn, PluginFnDef};
use hplugin::htspec::FromSpecValue;
use std::collections::HashMap;
use std::sync::Arc;

use super::source::{InlineKind, LITERAL_KEY, OIDC_PROVIDERS};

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

/// What `heph.auth.literal(v)` returns: `{"literal": v}`.
fn literal_ty() -> ParamType {
    ParamType::strukt(vec![(LITERAL_KEY, ParamType::String)])
}

/// A source's `fields`: material field → a JSON path, or a literal (D21).
fn field_map_ty() -> ParamType {
    ParamType::map(ParamType::union(vec![ParamType::String, literal_ty()]))
}

/// `oidc`'s `provider`: one of [`OIDC_PROVIDERS`], the list the parser checks.
fn oidc_provider_ty() -> ParamType {
    ParamType::one_of(OIDC_PROVIDERS.iter().copied())
}

/// `present.helper`: a presenter component, or a dict naming one under
/// `presenter` beside that presenter's settings — the two shapes
/// `parse_helper` dispatches on. Typed by the engine from every registered
/// presenter's declared settings ([`hplugin::credential::helper_union`]), so
/// a key no presenter takes, or a value of the wrong type, is refused before
/// the presenter's own check at parse.
pub(crate) fn helper_ty() -> ParamType {
    hplugin::credential::helper_ty()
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
        (
            "netrc",
            ParamType::strukt(vec![
                ("machines", strs()),
                ("login", ParamType::String),
                ("password", ParamType::String),
            ]),
        ),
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

/// An `http` source's `expires`: a JSON path, or `{"jwt_exp": <path>}`
/// naming a JWT whose `exp` is the expiry (R-D11).
pub(crate) fn http_expires_ty() -> ParamType {
    ParamType::union(vec![
        ParamType::String,
        ParamType::strukt(vec![("jwt_exp", ParamType::String)]),
    ])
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
        ("fields", field_map_ty()),
        ("expires", http_expires_ty()),
        // One argv, or a list of argvs each of which may be a bare string —
        // `parse_login`'s two shapes.
        ("login", ParamType::list(strs())),
        ("runner", ParamType::String),
        ("tools", strs()),
        ("env", str_map()),
        ("timeout", ParamType::String),
        ("yields", material_kind_ty()),
        ("ttl", ParamType::String),
        ("paths", str_map()),
        ("provider", oidc_provider_ty()),
        ("audience", ParamType::String),
        ("url", ParamType::String),
        ("headers", str_map()),
        ("probe", ParamType::one_of(["connect"])),
        ("request", socket_request_ty()),
    ])
}

/// A `socket` source's `request`: a path, or the full request.
fn socket_request_ty() -> ParamType {
    ParamType::union(vec![
        ParamType::String,
        ParamType::strukt(vec![
            (
                "method",
                ParamType::one_of(super::source::SOCKET_METHODS.iter().copied()),
            ),
            ("path", ParamType::String),
            ("headers", str_map()),
            ("body", ParamType::String),
        ]),
    ])
}

/// Copy each named argument that is set into the source dict.
fn copy_named(out: &mut HashMap<String, Value>, args: &FnArgs, keys: &[&str]) {
    for k in keys {
        if let Some(v) = args.named.get(*k)
            && !matches!(v, Value::Null())
        {
            out.insert((*k).to_string(), v.clone());
        }
    }
}

/// The material kinds a text source may declare (D4): every kind but
/// `files`, which a target or a passthrough yields.
fn material_kind_ty() -> ParamType {
    ParamType::one_of(
        MaterialKind::ALL
            .into_iter()
            .filter(|k| *k != MaterialKind::Files)
            .map(MaterialKind::as_str),
    )
}

/// A source constructor's `kind` (D4) and, where `with_ttl`, its `ttl`, put
/// into the source dict: `kind` travels as `yields`, since the dict's own
/// `kind` names the source kind.
fn apply_declared(out: &mut HashMap<String, Value>, args: &FnArgs, with_ttl: bool) {
    if let Some(k) = args.named.get("kind")
        && !matches!(k, Value::Null())
    {
        out.insert("yields".to_string(), k.clone());
    }
    if with_ttl
        && let Some(t) = args.named.get("ttl")
        && !matches!(t, Value::Null())
    {
        out.insert("ttl".to_string(), t.clone());
    }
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

/// `heph.auth.oidc`'s legacy provider name, kept so a declaration written
/// before GitHub's minting moved into the `gh` plugin still parses (D7).
pub(super) const LEGACY_PROVIDER: &str = "github_actions";

/// Where [`LEGACY_PROVIDER`] now lives: `heph.gh.actions_id_token`.
pub(super) const LEGACY_PLUGIN: &str = "gh";
pub(super) const LEGACY_FN: &str = "actions_id_token";

/// `heph.auth.oidc`. `generic` is the builtin `oidc` source.
/// `github_actions` (also the default) is the `gh` plugin's
/// `heph.gh.actions_id_token`, called through the engine's function
/// registry with the same arguments (D7): the `auth` plugin names no GitHub
/// endpoint itself (I16), and a workspace without the `gh` plugin is told
/// which entry to add.
struct Oidc {
    functions: Arc<FunctionSlot>,
}

#[async_trait]
impl PluginFn for Oidc {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let provider = match args.positional.first() {
            Some(Value::String(p)) if !p.is_empty() => p.clone(),
            _ => LEGACY_PROVIDER.to_string(),
        };
        if provider != LEGACY_PROVIDER {
            let mut out = HashMap::from([
                ("kind".to_string(), s("oidc")),
                ("provider".to_string(), s(provider)),
            ]);
            if let Some(a) = opt_str(&args, "audience") {
                out.insert("audience".to_string(), s(a));
            }
            apply_common(&mut out, &args);
            return Ok(Value::Map(out).into());
        }
        let registry = self.functions.get()?;
        let Some(target) = registry.get(LEGACY_PLUGIN, LEGACY_FN) else {
            anyhow::bail!(
                "heph.auth.oidc({LEGACY_PROVIDER:?}) is the `{LEGACY_PLUGIN}` plugin's \
                 `heph.{LEGACY_PLUGIN}.{LEGACY_FN}`, and this workspace does not configure the \
                 `{LEGACY_PLUGIN}` plugin: add its entry (`path:` or `url:` of its manifest) to \
                 `plugins:` in `.hephconfig`"
            );
        };
        let named = ["audience", "when", "credentials", "present", "hint"]
            .into_iter()
            .filter_map(|k| {
                args.named
                    .get(k)
                    .filter(|v| !matches!(v, Value::Null()))
                    .map(|v| (k.to_string(), v.clone()))
            })
            .collect();
        let func = Arc::clone(&target.func);
        drop(registry);
        func.call(
            ctx,
            FnArgs {
                positional: Vec::new(),
                named,
            },
        )
        .await
        .with_context(|| {
            format!("heph.auth.oidc({LEGACY_PROVIDER:?}) calling heph.{LEGACY_PLUGIN}.{LEGACY_FN}")
        })
    }
}

fn oidc_def(functions: Arc<FunctionSlot>) -> PluginFnDef {
    let mut named = vec![Param::optional(
        "audience",
        ParamType::String,
        Value::Null(),
    )];
    named.extend(common_source_params());
    named.sort_by_key(|p| p.name);
    PluginFnDef {
        name: "oidc".to_string(),
        signature: FnSignature {
            // `""` is listed because the body takes it for the default — the
            // schema says what the call accepts, not only what is documented.
            positional: vec![Param::optional(
                "provider",
                ParamType::one_of([LEGACY_PROVIDER, "generic", ""]),
                s(LEGACY_PROVIDER),
            )],
            named,
            variadic: None,
            returns: source_ty(),
        },
        doc: "A source minting a workload-identity token from the CI provider heph \
              detects. Probes that the provider is present — on a laptop that probe \
              fails cleanly, which is what lets this sit above the vendor-CLI source in \
              a chain that serves both. Yields `${id_token}`. `provider` is `generic` \
              or `github_actions`; `github_actions` (the default) is the `gh` plugin's \
              `heph.gh.actions_id_token`, so the workspace must configure that plugin."
            .to_string(),
        func: Arc::new(Oidc { functions }),
    }
}

pub fn definitions(functions: Arc<FunctionSlot>) -> Vec<PluginFnDef> {
    vec![
        // ---- field values ----
        def(
            "literal",
            vec![Param::required("value", ParamType::String)],
            vec![],
            literal_ty(),
            "A fixed value in a `file` or `exec` source's `fields`, inserted as written \
             rather than read from the source's output: `fields = {\"token\": \"Token\", \
             \"username\": heph.auth.literal(\"deploy\")}`. Not material: it is not \
             redacted, and it is part of the resolution key.",
            |args| {
                let value = match args.positional.first() {
                    Some(Value::String(v)) => v.clone(),
                    _ => anyhow::bail!("heph.auth.literal: `value` must be a string"),
                };
                Ok(Value::Map(HashMap::from([(
                    LITERAL_KEY.to_string(),
                    Value::String(value),
                )])))
            },
        ),
        // ---- source constructors ----
        source_def(
            "env",
            vec![Param::required("names", strs())],
            vec![Param::optional("kind", material_kind_ty(), Value::Null())],
            "A source reading host environment variables. Probes that each is set. \
             Yields one material field per name, lowercased: `env([\"API_TOKEN\"])` \
             yields `${api_token}`. `kind` declares the material kind it yields \
             (a registered kind's name, e.g. bearer, id_token, basic), checked by \
             name against the presenter: one variable then lands in the kind's \
             field, so `env([\"API_TOKEN\"], kind = \"bearer\")` yields `${token}`.",
            |args| {
                let names = positional_strings(args, "env", "`names`")?;
                let mut out = HashMap::from([
                    ("kind".to_string(), s("env")),
                    (
                        "names".to_string(),
                        Value::List(names.into_iter().map(Value::String).collect()),
                    ),
                ]);
                apply_declared(&mut out, args, false);
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "file",
            vec![Param::required("path", ParamType::String)],
            vec![
                Param::optional("fields", field_map_ty(), Value::Null()),
                Param::optional("expires", ParamType::String, Value::Null()),
                Param::optional("kind", material_kind_ty(), Value::Null()),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ],
            "A source reading a file on the host. Probes that the path exists. With \
             `fields` the file is parsed as JSON and each field is picked out by a \
             (possibly dotted) key; without it the whole file becomes `${value}`. A \
             field may instead be `heph.auth.literal(\"…\")`, a fixed value. \
             `expires` names the JSON key carrying the expiry — an absolute timestamp \
             or a duration in seconds, told apart by type, since vendors do both. \
             `kind` and `ttl` as on `heph.auth.exec`.",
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
                apply_declared(&mut out, args, true);
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "exec",
            vec![Param::required("run", strs())],
            vec![
                Param::optional("fields", field_map_ty(), Value::Null()),
                Param::optional("expires", ParamType::String, Value::Null()),
                Param::optional("login", ParamType::list(strs()), Value::Null()),
                Param::optional("runner", ParamType::String, Value::Null()),
                Param::optional("tools", strs(), Value::Null()),
                Param::optional("env", str_map(), Value::Null()),
                Param::optional("timeout", ParamType::String, Value::Null()),
                Param::optional("kind", material_kind_ty(), Value::Null()),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ],
            "A source running one command whose **stdout** is the credential. Probes \
             that `run[0]` resolves inside `runner`, then runs it there. With `tools` \
             (target addresses, optionally `|output`) the program comes from those \
             targets instead: the probe resolves their definitions and builds nothing, \
             the first fetch builds and stages them into a sandbox kept for the run, \
             and `run[0]` and each `login` argv[0] must name a file a tool provides — \
             a host binary of the same name is never run. With `tools` the command \
             runs in its kept sandbox, not the workspace root: name a workspace file \
             with `${workspace}` (in `run` after `run[0]`, or in `env`) or an absolute \
             path. `tools` and `runner` are \
             exclusive. Stdout is JSON \
             and `fields` maps material field → JSON key (keys may be dotted paths), \
             or → `heph.auth.literal(\"…\")`, a fixed value; with literals only, \
             stdout stays raw as `${value}`. `login` is a *list* of argvs, because some tools keep more than one login \
             store; `heph auth login` runs them when the probe skips this source or \
             acquiring from it fails, and `--force` runs them regardless. `env` sets \
             variables for the command and its `login` — the command's environment, \
             not a presentation — and `${workspace}` in a value is the workspace \
             root, so `env = {\"TOOL_CONFIG\": \"${workspace}/tool/config\"}` points \
             the tool at a config the repository commits. `PATH` is refused: the probe \
             looks the program up on this host's. `timeout` (default `5m`) stops a \
             command that has not exited by then and fails the source with \
             \"`<program>` timed out after <timeout>\"; it reaches no key. `kind` \
             declares the material kind it yields (a registered kind's name, e.g. \
             bearer, id_token, basic), checked by name against the presenter: a raw \
             stdout then lands in the kind's one field instead of `${value}` \
             (`kind = \"bearer\"` over a CLI that prints a token yields `${token}`; \
             `kind = \"basic\"` with a literal \
             `username` makes stdout the `password`), and a JSON one must name every \
             field the kind holds. `ttl` (e.g. `45m`) bounds material that reports no \
             expiry, set under the token's real life; it comes before the \
             credential's `ttl`. A command \
             that writes files is a target, not a source — there is deliberately no \
             way to name output files here.",
            |args| {
                let run = positional_strings(args, "exec", "`run`")?;
                let mut out = HashMap::from([
                    ("kind".to_string(), s("exec")),
                    (
                        "run".to_string(),
                        Value::List(run.into_iter().map(Value::String).collect()),
                    ),
                ]);
                for k in [
                    "fields", "expires", "login", "runner", "tools", "env", "timeout",
                ] {
                    if let Some(v) = args.named.get(k)
                        && !matches!(v, Value::Null())
                    {
                        out.insert(k.to_string(), v.clone());
                    }
                }
                apply_declared(&mut out, args, true);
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
             `passthrough(paths = {\"config\": \"~/.config/tool\"}, env = \
             {\"TOOL_CONFIG\": \"${file:config}\"})`. No product names: the author \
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
        oidc_def(functions),
        source_def(
            "http",
            vec![Param::required("url", ParamType::String)],
            vec![
                Param::optional("headers", str_map(), Value::Null()),
                Param::optional("fields", field_map_ty(), Value::Null()),
                Param::optional("expires", http_expires_ty(), Value::Null()),
                Param::optional("probe", ParamType::one_of(["connect"]), Value::Null()),
                Param::optional("timeout", ParamType::String, Value::Null()),
                Param::optional("kind", material_kind_ty(), Value::Null()),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ],
            "A source making one GET whose response is the credential, read as \
             `heph.auth.exec` reads stdout (`fields`, `expires`, `kind`, `ttl` alike): a \
             cloud metadata server, a local token endpoint. `expires` may also be \
             `{\"jwt_exp\": <path>}`: the JSON value at the path is a JWT whose `exp` claim, \
             parsed and not verified, is the expiry; a token without a usable `exp` has none. \
             `$NAME` in `url` or a header \
             value is a host variable, read when the credential is acquired (`$$` is a \
             literal `$`); material fetched with one is never kept on disk, since the next \
             job's environment may be another identity. Redirects are not followed, no \
             proxy is used, the body is bounded, and `timeout` (default `30s`) fails a \
             request that has not answered. The probe makes no request: the source applies \
             where its `when` says and every `$NAME` it reads is set; `probe = \"connect\"` \
             also opens a TCP connection to the URL's host, bounded at 5s.",
            |args| {
                let url = match args.positional.first() {
                    Some(Value::String(u)) if !u.is_empty() => u.clone(),
                    _ => anyhow::bail!("heph.auth.http: `url` is required"),
                };
                let mut out =
                    HashMap::from([("kind".to_string(), s("http")), ("url".to_string(), s(url))]);
                copy_named(
                    &mut out,
                    args,
                    &["headers", "fields", "expires", "probe", "timeout"],
                );
                apply_declared(&mut out, args, true);
                apply_common(&mut out, args);
                Ok(Value::Map(out))
            },
        ),
        source_def(
            "socket",
            vec![Param::required("path", ParamType::String)],
            vec![
                Param::optional("request", socket_request_ty(), Value::Null()),
                Param::optional("fields", field_map_ty(), Value::Null()),
                Param::optional("expires", ParamType::String, Value::Null()),
                Param::optional("timeout", ParamType::String, Value::Null()),
                Param::optional("kind", material_kind_ty(), Value::Null()),
                Param::optional("ttl", ParamType::String, Value::Null()),
            ],
            "A source making one HTTP request over a Unix socket, whose response is the \
             credential, read as `heph.auth.http` reads it: a SPIFFE Workload API sidecar, \
             a local broker. No network. `path` is the socket (`~/` is the home directory, \
             a relative path is from the workspace root), shorter than 104 bytes. \
             `request` is the request path (default `\"/\"`) or a dict of `method` (GET or \
             POST), `path`, `headers` and `body`, in which `$NAME` is a host variable as in \
             `heph.auth.http`. The probe checks that the socket exists.",
            |args| {
                let path = match args.positional.first() {
                    Some(Value::String(p)) if !p.is_empty() => p.clone(),
                    _ => anyhow::bail!("heph.auth.socket: `path` is required"),
                };
                let mut out = HashMap::from([
                    ("kind".to_string(), s("socket")),
                    ("path".to_string(), s(path)),
                ]);
                copy_named(&mut out, args, &["request", "fields", "expires", "timeout"]);
                apply_declared(&mut out, args, true);
                apply_common(&mut out, args);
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
                let mut helper = vec![("presenter", s("aws"))];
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
                        ("presenter", s("aws")),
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
            "Present an OIDC token as Google **workload identity federation**: a \
             `0600` token file plus the `external_account` document ADC consumers know \
             how to use, pointed at by both `GOOGLE_APPLICATION_CREDENTIALS` and \
             `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. Setting the override as well as \
             the ADC variable is what collapses gcloud's two independent logins into \
             one credential. `audience` is the full pool-provider audience \
             (`//iam.googleapis.com/projects/…`); pass `impersonate` when the service \
             does not accept a federated identity directly — Cloud Run, kubectl from \
             inside GKE and HCP Terraform all require it.",
            |args| {
                let audience = req_str(args, "audience", "gcp")?;
                let impersonate = opt_str(args, "impersonate");
                Ok(map(vec![
                    (
                        "files",
                        map(vec![
                            ("token", s("${id_token}")),
                            (
                                "adc",
                                s(gcp_external_account(&audience, impersonate.as_deref())),
                            ),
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
                            ("presenter", s("gh.git")),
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
            vec![Param::optional(
                "username",
                ParamType::String,
                Value::Null(),
            )],
            "Present the credential through the **Docker credential-helper** protocol: \
             heph writes a `DOCKER_CONFIG` directory whose `credHelpers` names each \
             registry, and prepends the directory holding a `docker-credential-heph` \
             shim to `PATH`. This is the only presentation that touches `PATH`, because \
             Docker resolves a helper by executable name. `username` is the name a \
             token-only credential is answered under, the registry's own convention; \
             without it the material must hold its own, and a token-only source is \
             refused at parse.",
            |args| {
                let registries = positional_strings(args, "docker", "`registries`")?;
                let mut helper = vec![
                    ("presenter", s("oci.docker")),
                    (
                        "registries",
                        Value::List(registries.into_iter().map(Value::String).collect()),
                    ),
                ];
                // Only when set: a declaration without it keeps its
                // resolution key. The signature holds it to a string; the
                // presenter's check refuses an empty one.
                if let Some(v @ Value::String(_)) = args.named.get("username") {
                    helper.push(("username", v.clone()));
                }
                Ok(map(vec![("helper", map(helper))]))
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
                        ("presenter", s("gh.git")),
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
            "Present the credential as netrc entries, one per machine, in a `0600` \
             netrc file plus `NETRC` pointing at it. Every netrc credential of one \
             target shares that file, so a target can hold one per host; two covering \
             the same machine are refused. The fallback of last resort: no callback \
             and no expiry field, so it is a snapshot. It is here because Go's module \
             fetch over HTTPS honours it, and private Go modules otherwise have no \
             credential path at all. It is also what `http_fetch` reads: the entry \
             naming the URL's host is sent as basic auth. Each material field in \
             `login` and `password` is written as `${netrc:<field>}`, so a value that \
             is not one netrc token (empty, holding whitespace, or starting with `\"`) \
             is refused when presented, naming the field and never the value.",
            |args| {
                let machines = positional_strings(args, "netrc", "`machines`")?;
                let login = opt_str(args, "login").unwrap_or_else(|| "${username}".to_string());
                let password = opt_str(args, "password").unwrap_or_else(|| "${token}".to_string());
                let login = as_netrc_tokens("login", &login)?;
                let password = as_netrc_tokens("password", &password)?;
                Ok(map(vec![(
                    "netrc",
                    map(vec![
                        (
                            "machines",
                            Value::List(machines.into_iter().map(Value::String).collect()),
                        ),
                        ("login", s(login)),
                        ("password", s(password)),
                    ]),
                )]))
            },
        ),
    ]
}

/// `heph.auth.netrc`'s `login` or `password` template, with each material
/// field `${name}` written as `${netrc:name}`, which the host refuses at render
/// when the value is not one netrc token (empty, whitespace, a leading `"`).
///
/// The literal text around the fields is known here, so it is checked here:
/// whitespace in it would split the token whatever the material is. Every
/// other reference is kept as written.
fn as_netrc_tokens(param: &str, tmpl: &str) -> anyhow::Result<String> {
    use anyhow::Context as _;
    use hcore::template::Piece;
    let mut out = String::with_capacity(tmpl.len() + 8);
    for piece in hcore::template::parse(tmpl).with_context(|| format!("`{param}`"))? {
        match piece {
            Piece::Text(t) => {
                if t.chars().any(char::is_whitespace) {
                    anyhow::bail!("`{param}` holds whitespace, which would split its netrc token");
                }
                out.push_str(t);
            }
            Piece::Escape => out.push_str("$$"),
            Piece::Ref(r) if r.kind.is_none() => {
                out.push_str("${");
                out.push_str(super::present::NETRC_KIND);
                out.push(':');
                out.push_str(r.arg);
                out.push('}');
            }
            Piece::Ref(r) => out.push_str(r.raw),
        }
    }
    Ok(out)
}

/// The `external_account` document `heph.auth.gcp` generates.
///
/// The file-sourced form, rather than the URL-sourced one Google's own Action
/// writes: heph already holds the token and does not need to hand a caller a live
/// minting endpoint plus its bearer token.
///
/// Written out as a function with a test rather than inline, because it is the one
/// preset expansion most likely to be wrong if hand-typed and the failure is a
/// message from inside Google's SDK.
fn gcp_external_account(audience: &str, impersonate: Option<&str>) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugincredential::present::Presentation;
    use crate::plugincredential::source::SourceDecl;

    /// One case: the function name, its positionals, and its named arguments.
    type Case = (&'static str, Vec<Value>, Vec<(&'static str, Value)>);

    /// Stands in for `heph.gh.actions_id_token`: an http source whose URL
    /// carries the named arguments it was given, sorted, so a test sees what
    /// `oidc("github_actions")` forwarded.
    struct StubIdToken;

    #[async_trait]
    impl PluginFn for StubIdToken {
        async fn call(&self, _: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
            let mut seen: Vec<String> = args
                .named
                .iter()
                .map(|(k, v)| match v {
                    Value::String(v) => format!("{k}={v}"),
                    _ => k.clone(),
                })
                .collect();
            seen.sort();
            assert!(args.positional.is_empty(), "forwarded positionals");
            Ok(Value::Map(HashMap::from([
                ("kind".to_string(), s("http")),
                ("url".to_string(), s(&format!("$U&{}", seen.join("&")))),
                ("yields".to_string(), s("id_token")),
            ]))
            .into())
        }
    }

    /// `auth`'s functions in a sealed registry, with the stub as
    /// `heph.gh.actions_id_token` when `with_gh`.
    fn registry(with_gh: bool) -> (Arc<hplugin::function::FunctionRegistry>, Arc<FunctionSlot>) {
        let slot = FunctionSlot::new();
        let mut reg = hplugin::function::FunctionRegistry::default();
        reg.insert("auth", definitions(Arc::clone(&slot)))
            .expect("auth");
        if with_gh {
            reg.insert(
                LEGACY_PLUGIN,
                vec![PluginFnDef {
                    name: LEGACY_FN.to_string(),
                    signature: FnSignature {
                        positional: vec![],
                        named: vec![],
                        variadic: None,
                        returns: source_ty(),
                    },
                    doc: String::new(),
                    func: Arc::new(StubIdToken),
                }],
            )
            .expect("gh");
        }
        let reg = Arc::new(reg);
        slot.seal(&reg);
        (reg, slot)
    }

    fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> anyhow::Result<Value> {
        call_in(true, name, positional, named)
    }

    fn call_in(
        with_gh: bool,
        name: &str,
        positional: Vec<Value>,
        named: &[(&str, Value)],
    ) -> anyhow::Result<Value> {
        let (reg, _slot) = registry(with_gh);
        let f = reg
            .get("auth", name)
            .ok_or_else(|| anyhow::anyhow!("no such function {name}"))?
            .func
            .clone();
        let args = FnArgs {
            positional,
            named: named
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        };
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
                "http",
                vec![s("http://169.254.169.254/token?aud=$AUD")],
                vec![
                    (
                        "headers",
                        Value::Map(
                            [("Metadata-Flavor".to_string(), s("Google"))]
                                .into_iter()
                                .collect(),
                        ),
                    ),
                    ("probe", s("connect")),
                    ("timeout", s("5s")),
                    ("kind", s("id_token")),
                    ("ttl", s("10m")),
                ],
            ),
            ("http", vec![s("https://h/t")], vec![]),
            ("socket", vec![s("~/.svc/agent.sock")], vec![]),
            (
                "socket",
                vec![s("run/agent.sock")],
                vec![
                    (
                        "request",
                        Value::Map(
                            [
                                ("method".to_string(), s("POST")),
                                ("path".to_string(), s("/v1/token")),
                                ("body".to_string(), s(r#"{"aud":"$AUD"}"#)),
                            ]
                            .into_iter()
                            .collect(),
                        ),
                    ),
                    ("timeout", s("2s")),
                    ("kind", s("bearer")),
                ],
            ),
            (
                "socket",
                vec![s("/run/agent.sock")],
                vec![("request", s("/token"))],
            ),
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
        let source = source_ty();
        assert_eq!(
            field_ty(&source, "kind"),
            ParamType::one_of([
                "env",
                "file",
                "exec",
                "passthrough",
                "oidc",
                "http",
                "socket"
            ])
        );
        assert_eq!(
            field_ty(&source, "provider"),
            ParamType::one_of(["generic"])
        );
        // The helper names a presenter component: an open set, which the
        // registry checks, so the schema offers no literals for it.
        let helper = field_ty(&presentation_ty(), "helper");
        assert!(helper.literals().is_empty(), "{}", helper.render());

        let defs = definitions(FunctionSlot::new());
        let oidc = defs.iter().find(|d| d.name == "oidc").expect("oidc");
        let provider = &oidc.signature.positional[0].ty;
        for ok in ["github_actions", "generic", ""] {
            assert!(provider.matches(&s(ok)), "{ok:?} is accepted by the call");
            call("oidc", vec![s(ok)], &[]).unwrap_or_else(|e| panic!("{ok:?}: {e:#}"));
        }
        assert!(!provider.matches(&s("github")));
    }

    /// D7: `oidc("github_actions")`, and the default, is the `gh` plugin's
    /// `actions_id_token`, called with every non-null named argument and no
    /// positional. `generic` stays the builtin `oidc` source.
    #[test]
    fn oidc_github_actions_calls_the_gh_function_with_its_arguments() {
        let want = s("$U&audience=sts.amazonaws.com&hint=h&when=ci");
        for provider in [vec![s("github_actions")], vec![s("")], vec![]] {
            let got = call(
                "oidc",
                provider.clone(),
                &[
                    ("audience", s("sts.amazonaws.com")),
                    ("when", s("ci")),
                    ("hint", s("h")),
                    ("credentials", Value::Null()),
                ],
            )
            .expect("call");
            let Value::Map(m) = got else {
                panic!("not a dict: {got:?}");
            };
            assert_eq!(m.get("kind"), Some(&s("http")), "{provider:?}");
            assert_eq!(m.get("url"), Some(&want), "{provider:?}");
        }
        let generic = call("oidc", vec![s("generic")], &[("audience", s("a"))]).expect("generic");
        assert_eq!(
            generic,
            Value::Map(HashMap::from([
                ("kind".to_string(), s("oidc")),
                ("provider".to_string(), s("generic")),
                ("audience".to_string(), s("a")),
            ]))
        );
    }

    /// D7: without the `gh` plugin the legacy name fails at the call, naming
    /// the function it is and the `.hephconfig` entry that supplies it.
    /// `generic` needs no plugin.
    #[test]
    fn oidc_github_actions_without_the_gh_plugin_names_the_entry_to_add() {
        for provider in [vec![s("github_actions")], vec![]] {
            let err = call_in(false, "oidc", provider, &[]).expect_err("refused");
            let msg = format!("{err:#}");
            for want in [
                "heph.gh.actions_id_token",
                "`gh` plugin",
                "plugins:",
                ".hephconfig",
            ] {
                assert!(msg.contains(want), "{want:?} missing from: {msg}");
            }
        }
        call_in(false, "oidc", vec![s("generic")], &[]).expect("generic needs no plugin");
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
                        m(vec![
                            ("presenter", s("oci.docker")),
                            ("registries", s("ghcr.io")),
                        ]),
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
            m(vec![
                ("kind", s("http")),
                ("url", s("https://h/t?k=$K")),
                ("headers", m(vec![("Authorization", s("Bearer $T"))])),
                ("fields", m(vec![("token", s("access_token"))])),
                ("expires", s("expires_in")),
                ("probe", s("connect")),
                ("timeout", s("10s")),
            ]),
            m(vec![("kind", s("socket")), ("path", s("/run/s.sock"))]),
            m(vec![
                ("kind", s("socket")),
                ("path", s("/run/s.sock")),
                ("request", s("/token")),
            ]),
            m(vec![
                ("kind", s("socket")),
                ("path", s("/run/s.sock")),
                (
                    "request",
                    m(vec![
                        ("method", s("POST")),
                        ("path", s("/token")),
                        ("headers", m(vec![("X-A", s("$A"))])),
                        ("body", s("{}")),
                    ]),
                ),
            ]),
        ];
        let entry = source_entry_ty();
        for v in cases {
            SourceDecl::parse(&v).unwrap_or_else(|e| panic!("{v:?} does not parse: {e:#}"));
            assert!(entry.matches(&v), "{v:?} parses but the schema refuses it");
        }
        // The closed sets of the request kinds: a near-miss is refused by
        // both the parser and the schema.
        for near_miss in [
            m(vec![
                ("kind", s("http")),
                ("url", s("https://h/")),
                ("probe", s("tcp")),
            ]),
            m(vec![
                ("kind", s("socket")),
                ("path", s("/run/s.sock")),
                ("request", m(vec![("method", s("PUT"))])),
            ]),
        ] {
            SourceDecl::parse(&near_miss).expect_err("near miss");
            assert!(!entry.matches(&near_miss), "{near_miss:?}");
        }
        // And the other direction, for the enums: a near-miss is refused by both.
        let typo = m(vec![("kind", s("execs")), ("run", s("x"))]);
        SourceDecl::parse(&typo).expect_err("unknown kind");
        assert!(!entry.matches(&typo));
        // Neither shape: refused by both.
        SourceDecl::parse(&Value::Int(1)).expect_err("an int is no source");
        assert!(!entry.matches(&Value::Int(1)));
    }

    /// `Presentation`'s own schema takes every helper shape `parse_helper`
    /// does — the shorthand and a dict of any presenter's config — so the
    /// LSP never flags a helper the parser accepts.
    #[test]
    fn the_helper_schema_takes_every_shape_parse_helper_does() {
        let m = |pairs: Vec<(&str, Value)>| {
            Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let schema = Presentation::spec_param_type();
        let helper = field_ty(&presentation_ty(), "helper");
        assert_eq!(helper, helper_ty());
        for v in [
            s("k8s.kubernetes"),
            m(vec![
                ("presenter", s("aws")),
                ("profile", s("ecr")),
                ("default", Value::Bool(true)),
            ]),
            m(vec![
                ("presenter", s("gh.git")),
                ("hosts", list(&["github.com"])),
            ]),
        ] {
            assert!(helper.matches(&v), "{v:?}");
            let presentation = m(vec![("helper", v)]);
            assert!(schema.matches(&presentation), "{presentation:?}");
            Presentation::parse(&presentation)
                .unwrap_or_else(|e| panic!("{presentation:?}: {e:#}"));
        }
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
            (
                "docker",
                vec![list(&["ghcr.io"])],
                vec![("username", s("x-access-token"))],
            ),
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

    /// `username` reaches the helper only when passed, so a declaration
    /// without it keeps the helper dict, and the resolution key, it had.
    #[test]
    fn docker_sets_username_only_when_passed() {
        let helper = |named: &[(&str, Value)]| {
            let v = call("docker", vec![list(&["ghcr.io"])], named).expect("call");
            let Value::Map(m) = v else {
                panic!("a presentation is a dict")
            };
            let Some(Value::Map(h)) = m.get("helper").cloned() else {
                panic!("a docker presentation is a helper dict")
            };
            h
        };
        let bare = helper(&[]);
        assert_eq!(
            bare.keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            ["presenter", "registries"].into()
        );
        assert_eq!(helper(&[("username", Value::Null())]), bare);
        let named = helper(&[("username", s("oauth2accesstoken"))]);
        assert_eq!(named.get("username"), Some(&s("oauth2accesstoken")));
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
        assert_eq!(h.presenter, "aws");
        assert_eq!(
            h.config_value(),
            serde_json::json!({
                "profile": "ecr",
                "role": "arn:aws:iam::123:role/deployer",
                "session_name": "ci",
            })
        );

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
        assert_eq!(h.presenter, "aws");
        // No `role`: a callback, not a web identity.
        assert_eq!(
            h.config_value(),
            serde_json::json!({"profile": "ecr", "default": true})
        );
    }

    #[test]
    fn the_gcp_document_is_the_file_sourced_external_account_form() {
        let doc: serde_json::Value =
            serde_json::from_str(&gcp_external_account("//iam.googleapis.com/x", None))
                .expect("valid json");
        assert_eq!(doc["type"], "external_account");
        assert_eq!(doc["audience"], "//iam.googleapis.com/x");
        assert_eq!(doc["credential_source"]["file"], "${file:token}");
        // Absent without `impersonate`: adding it unconditionally would change
        // which identity the credential ends up being.
        assert!(doc.get("service_account_impersonation_url").is_none());

        let imp: serde_json::Value =
            serde_json::from_str(&gcp_external_account("//a", Some("sa@p.iam"))).expect("json");
        assert_eq!(
            imp["service_account_impersonation_url"],
            "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/sa@p.iam:generateAccessToken"
        );
    }

    #[test]
    fn netrc_is_a_typed_presentation_of_every_machine() {
        let v = call("netrc", vec![list(&["a.corp", "b.corp"])], &[]).expect("call");
        let p = Presentation::parse(&v).expect("parse");
        let n = p.netrc.expect("a typed netrc presentation");
        assert_eq!(n.machines, ["a.corp", "b.corp"]);
        assert_eq!(n.login.raw(), "${netrc:username}");
        assert_eq!(n.password.raw(), "${netrc:token}");
        // The host owns the file and `NETRC`: the preset writes neither.
        assert!(
            p.files.is_empty() && p.env.is_empty(),
            "{:?}",
            (p.files, p.env)
        );
    }

    /// A hand-written `netrc` presentation is checked on the declaration: a
    /// machine that is not one token, none at all, or `NETRC` / a `netrc`
    /// file of its own beside it.
    #[test]
    fn a_typed_netrc_is_checked_where_it_is_declared() {
        let netrc = |machines: &[&str]| {
            map(vec![
                ("machines", list(machines)),
                ("login", s("${username}")),
                ("password", s("${token}")),
            ])
        };
        for (v, want) in [
            (
                map(vec![("netrc", netrc(&["a corp"]))]),
                "netrc machine \"a corp\" holds whitespace",
            ),
            (
                map(vec![("netrc", netrc(&[]))]),
                "at least one entry in `machines`",
            ),
            (
                map(vec![
                    ("netrc", netrc(&["a.corp"])),
                    ("env", map(vec![("NETRC", s("/x"))])),
                ]),
                "`NETRC` in `env` beside `netrc`",
            ),
            (
                map(vec![
                    ("netrc", netrc(&["a.corp"])),
                    ("files", map(vec![("netrc", s("x"))])),
                ]),
                "a `files` entry named `netrc` beside `netrc`",
            ),
        ] {
            let err = Presentation::parse(&v).expect_err(want);
            assert!(format!("{err:#}").contains(want), "{want}: {err:#}");
        }
        Presentation::parse(&map(vec![("netrc", netrc(&["a.corp"]))])).expect("well-formed");
    }

    /// 3d: each material field in `login`/`password` becomes a netrc token the
    /// host checks at render; literal text that cannot be one token is
    /// refused here, naming the argument.
    #[test]
    fn netrc_fields_are_written_as_netrc_tokens() {
        let v = call(
            "netrc",
            vec![list(&["a.corp"])],
            &[("login", s("ci-${user}")), ("password", s("$${token}"))],
        )
        .expect("call");
        let n = Presentation::parse(&v)
            .expect("parse")
            .netrc
            .expect("netrc");
        assert_eq!(
            (n.login.raw(), n.password.raw()),
            ("ci-${netrc:user}", "$${token}")
        );
        for (param, value, want) in [
            ("login", "my user", "`login` holds whitespace"),
            ("password", "${token} x", "`password` holds whitespace"),
        ] {
            let err =
                call("netrc", vec![list(&["a.corp"])], &[(param, s(value))]).expect_err(value);
            assert!(format!("{err:#}").contains(want), "{value:?}: {err:#}");
        }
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

    /// O4: core (`heph.auth.*`) has no source preset for a product. This
    /// guards `auth` only: a vendor's convenience functions live in its own
    /// plugin (`heph.aws.*`, `heph.gcp.*`, `heph.gh.*`), as pure expansions
    /// to these generic sources.
    #[test]
    fn there_is_no_source_preset_for_any_product() {
        let names: Vec<&str> = definitions(FunctionSlot::new())
            .iter()
            .map(|d| d.name.clone())
            .map(|n| Box::leak(n.into_boxed_str()) as &str)
            .collect();
        for banned in ["vault", "op", "onepassword", "aws_sso", "gcloud", "az"] {
            assert!(
                !names.contains(&banned),
                "`heph.auth.{banned}` must not exist: core ships no source preset (the list has \
                 no end); a vendor's function belongs to the vendor's plugin"
            );
        }
    }

    #[test]
    fn every_function_is_documented() {
        for d in definitions(FunctionSlot::new()) {
            assert!(!d.doc.is_empty(), "heph.auth.{} has no doc", d.name);
        }
    }
}
