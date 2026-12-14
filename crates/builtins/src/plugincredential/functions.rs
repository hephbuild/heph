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
//! encode wire formats with exactly one correct spelling — a netrc entry — and
//! hand-rolling those is how you get a subtly wrong one. A format a vendor
//! fixes (e.g. a cloud SDK's variables) is that vendor's plugin's function,
//! `heph.<plugin>.*`, never one of these.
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
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionSlot, PluginFn, PluginFnDef};
use hplugin::htspec::FromSpecValue;
use std::collections::HashMap;
use std::sync::Arc;

use super::source::{InlineKind, LITERAL_KEY, OIDC_DETECT, OIDC_PROVIDERS};
use super::sources::{GENERIC_OIDC_TOKEN, GENERIC_OIDC_TOKEN_FILE};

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

/// `heph.auth.oidc`: the function the builtin [`OIDC_PROVIDERS`] are
/// declared under, so no other plugin can declare one of their names.
pub(crate) const OIDC_FN: &str = "oidc";

/// What the auth plugin declares as a whole: its builtin identity-token
/// providers, each minted by [`OIDC_FN`], declared like any plugin's so the
/// registry refuses another plugin naming one (`heph.auth.oidc` answers them
/// itself and would never reach it). `generic` is available where its probe
/// applies: either of its variables set.
pub fn credential_decl() -> hplugin::credential::PluginCredentialDecl {
    use hplugin::credential::{Availability, IdTokenProvider};
    hplugin::credential::PluginCredentialDecl {
        id_token_providers: OIDC_PROVIDERS
            .iter()
            .map(|p| match *p {
                "generic" => IdTokenProvider::new(p, OIDC_FN)
                    .available_when(Availability::env(&[GENERIC_OIDC_TOKEN]))
                    .available_when(Availability::env(&[GENERIC_OIDC_TOKEN_FILE])),
                _ => IdTokenProvider::new(p, OIDC_FN),
            })
            .collect(),
        ..hplugin::credential::PluginCredentialDecl::default()
    }
}

/// `oidc`'s `provider`: one of [`OIDC_PROVIDERS`], the list the parser
/// checks, or [`OIDC_DETECT`] with `candidates`.
fn oidc_provider_ty() -> ParamType {
    ParamType::one_of(OIDC_PROVIDERS.iter().copied().chain([OIDC_DETECT]))
}

/// A detecting `oidc` source's `candidates` (`SourceKind::Detect`): each
/// the source naming the provider would have been, and the rules under which
/// it is available (`hplugin::credential::Availability`'s JSON).
fn oidc_candidates_ty() -> ParamType {
    let file_check = ParamType::union(vec![
        ParamType::strukt(vec![("path", ParamType::String)]),
        ParamType::strukt(vec![("env", ParamType::String)]),
    ]);
    ParamType::list(ParamType::strukt(vec![
        ("provider", ParamType::String),
        (
            "available",
            ParamType::list(ParamType::strukt(vec![
                ("env", strs()),
                ("files", ParamType::list(file_check)),
            ])),
        ),
        ("source", source_fields_ty(false)),
    ]))
}

/// An availability rule as the value a detecting source carries.
fn availability_value(rule: &hplugin::credential::Availability) -> Value {
    use hplugin::credential::FileCheck;
    let files = rule
        .files
        .iter()
        .map(|f| {
            let (k, v) = match f {
                FileCheck::Path(p) => ("path", p),
                FileCheck::Env(n) => ("env", n),
            };
            Value::Map(HashMap::from([(k.to_string(), s(v.clone()))]))
        })
        .collect();
    Value::Map(HashMap::from([
        (
            "env".to_string(),
            Value::List(rule.env.iter().cloned().map(s).collect()),
        ),
        ("files".to_string(), Value::List(files)),
    ]))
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
    source_fields_ty(true)
}

/// [`source_ty`]; `candidates` only at the top, since a candidate is never
/// itself a detecting source.
fn source_fields_ty(with_candidates: bool) -> ParamType {
    let mut fields = vec![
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
    ];
    if with_candidates {
        fields.push(("candidates", oidc_candidates_ty()));
    }
    ParamType::strukt(fields)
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

/// The material kind a text source declares (D4), by name. Which kinds exist
/// is the registry's, which plugins fill: the host refuses a name no
/// registered kind has when it checks the credential, not here.
fn material_kind_ty() -> ParamType {
    ParamType::String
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

/// `heph.auth.oidc`. `generic` is the builtin `oidc` source. Any other
/// provider is the function a plugin declares for it
/// ([`IdTokenProvider`](hplugin::credential::IdTokenProvider)), called
/// through the engine's function registry with the same arguments (G8): the
/// `auth` plugin names no provider's endpoint itself (I16), and a provider no
/// configured plugin declares is refused, listing those that are.
struct Oidc {
    functions: Arc<FunctionSlot>,
}

#[async_trait]
impl PluginFn for Oidc {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        match args.positional.first() {
            Some(Value::String(p)) => self.named(ctx, p, &args).await,
            _ => self.detecting(ctx, &args).await,
        }
    }
}

impl Oidc {
    /// A bare `heph.auth.oidc(...)`: a detecting source whose candidates are
    /// every provider that says when it is available — the builtins, then
    /// the plugins' by name — each the source naming it returns. Reads no
    /// environment: the host picks at fetch (`SourceDecl::detect`).
    async fn detecting(&self, ctx: &FnCallContext<'_>, args: &FnArgs) -> anyhow::Result<FnOutcome> {
        let providers: Vec<(String, Vec<hplugin::credential::Availability>)> = {
            let registry = self.functions.get()?;
            credential_decl()
                .id_token_providers
                .into_iter()
                .map(|p| (p.name, p.available))
                .chain(
                    registry
                        .id_token_provider_decls()
                        .filter(|(_, d)| !OIDC_PROVIDERS.contains(&d.name.as_str()))
                        .map(|(_, d)| (d.name.clone(), d.available.clone())),
                )
                .filter(|(_, available)| !available.is_empty())
                .collect()
        };
        let mut outcome = FnOutcome::from(Value::Null());
        let mut candidates = Vec::with_capacity(providers.len());
        for (provider, available) in providers {
            let inner = self.named(ctx, &provider, args).await?;
            let source = outcome.absorb(inner);
            candidates.push(Value::Map(HashMap::from([
                ("provider".to_string(), s(provider)),
                (
                    "available".to_string(),
                    Value::List(available.iter().map(availability_value).collect()),
                ),
                ("source".to_string(), source),
            ])));
        }
        let mut out = HashMap::from([
            ("kind".to_string(), s("oidc")),
            ("provider".to_string(), s(OIDC_DETECT)),
            ("candidates".to_string(), Value::List(candidates)),
        ]);
        apply_common(&mut out, args);
        outcome.set_value(Value::Map(out));
        Ok(outcome)
    }

    /// `heph.auth.oidc("<provider>", ...)`.
    async fn named(
        &self,
        ctx: &FnCallContext<'_>,
        provider: &str,
        args: &FnArgs,
    ) -> anyhow::Result<FnOutcome> {
        let provider = provider.to_string();
        if OIDC_PROVIDERS.contains(&provider.as_str()) {
            let mut out = HashMap::from([
                ("kind".to_string(), s("oidc")),
                ("provider".to_string(), s(provider)),
            ]);
            if let Some(a) = opt_str(args, "audience") {
                out.insert("audience".to_string(), s(a));
            }
            apply_common(&mut out, args);
            return Ok(Value::Map(out).into());
        }
        let registry = self.functions.get()?;
        let Some((plugin, func)) = registry.id_token_provider(&provider) else {
            // The auth plugin declares its builtins too, so a registry that
            // holds it lists them already: builtins first, once.
            let known: Vec<&str> = OIDC_PROVIDERS
                .iter()
                .copied()
                .chain(
                    registry
                        .id_token_providers()
                        .filter(|p| !OIDC_PROVIDERS.contains(p)),
                )
                .collect();
            anyhow::bail!(
                "heph.auth.oidc({provider:?}): no configured plugin provides the identity-token \
                 provider {provider:?}; the providers are {}. A plugin declares its own; `heph \
                 tool plugins` lists the configured plugins",
                known.join(", ")
            );
        };
        let target = registry.resolve(plugin, func)?;
        let what = format!("heph.auth.oidc({provider:?}) calling heph.{plugin}.{func}");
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
        .context(what)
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
        name: OIDC_FN.to_string(),
        signature: FnSignature {
            // Which providers exist is known only once every plugin has
            // registered, so the schema says string and the body checks.
            // Without one, the host picks the one available at fetch.
            positional: vec![Param::optional(
                "provider",
                ParamType::String,
                Value::Null(),
            )],
            named,
            variadic: None,
            returns: source_ty(),
        },
        doc: "A source minting a workload-identity token. Probes that the provider is \
              present — on a laptop that probe fails cleanly, which is what lets this sit \
              above a CLI source in a chain that serves both. Yields `${id_token}`. \
              Without `provider`, heph uses the one provider available where the credential \
              is fetched (each declares when it is), and refuses when none or several are. \
              `provider` is `generic` (a token named by variable or file) or a provider a \
              configured plugin declares, whose function this calls with the same \
              arguments; `heph tool plugins` lists the configured plugins."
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
        // `azure_workload` moves to plugin-azure in cred/5 (G7).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugincredential::present::Presentation;
    use crate::plugincredential::source::SourceDecl;

    /// One case: the function name, its positionals, and its named arguments.
    type Case = (&'static str, Vec<Value>, Vec<(&'static str, Value)>);

    /// The fixture plugin declaring an identity-token provider, the
    /// provider's name and the function minting it.
    const IDP_PLUGIN: &str = "idp";
    const IDP_PROVIDER: &str = "fixture_ci";
    const IDP_FN: &str = "mint";
    /// What makes the fixture provider available.
    const IDP_ENV: &str = "FIXTURE_ID_TOKEN";

    /// Stands in for a plugin's minting function: an http source whose URL
    /// carries the named arguments it was given, sorted, so a test sees what
    /// `oidc(IDP_PROVIDER)` forwarded.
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
    /// `heph.idp.mint`, declared the provider `fixture_ci`, when `with_idp`.
    /// The identity-token providers the auth plugin declares, as the engine
    /// registers them: its plugin declaration.
    fn auth_providers() -> Vec<hplugin::credential::IdTokenProvider> {
        credential_decl().id_token_providers
    }

    /// A plugin declaring a builtin provider's name is refused at
    /// registration: `heph.auth.oidc` answers that name itself and would
    /// never call the plugin's function.
    #[test]
    fn a_plugin_declaring_a_builtin_oidc_provider_is_refused() {
        let mut reg = hplugin::function::FunctionRegistry::default();
        reg.insert_with("auth", definitions(FunctionSlot::new()), &auth_providers())
            .expect("auth");
        for builtin in OIDC_PROVIDERS {
            let err = reg
                .insert_with(
                    IDP_PLUGIN,
                    vec![PluginFnDef {
                        name: IDP_FN.to_string(),
                        signature: FnSignature {
                            positional: vec![],
                            named: vec![],
                            variadic: None,
                            returns: source_ty(),
                        },
                        doc: String::new(),
                        func: Arc::new(StubIdToken),
                    }],
                    &[hplugin::credential::IdTokenProvider::new(builtin, IDP_FN)],
                )
                .expect_err("a builtin provider name is the auth plugin's");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!(
                    "identity-token provider `{builtin}`, which plugin \"auth\" already provides"
                )),
                "{msg}"
            );
        }
        assert_eq!(reg.id_token_provider("generic"), Some(("auth", OIDC_FN)));
    }

    fn registry(with_idp: bool) -> (Arc<hplugin::function::FunctionRegistry>, Arc<FunctionSlot>) {
        let slot = FunctionSlot::new();
        let mut reg = hplugin::function::FunctionRegistry::default();
        reg.insert_with("auth", definitions(Arc::clone(&slot)), &auth_providers())
            .expect("auth");
        if with_idp {
            reg.insert_with(
                IDP_PLUGIN,
                vec![PluginFnDef {
                    name: IDP_FN.to_string(),
                    signature: FnSignature {
                        positional: vec![],
                        named: vec![],
                        variadic: None,
                        returns: source_ty(),
                    },
                    doc: String::new(),
                    func: Arc::new(StubIdToken),
                }],
                &[
                    hplugin::credential::IdTokenProvider::new(IDP_PROVIDER, IDP_FN)
                        .available_when(hplugin::credential::Availability::env(&[IDP_ENV])),
                ],
            )
            .expect("idp");
        }
        let reg = Arc::new(reg);
        slot.seal(&reg);
        (reg, slot)
    }

    fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> anyhow::Result<Value> {
        call_in(true, name, positional, named)
    }

    fn call_in(
        with_idp: bool,
        name: &str,
        positional: Vec<Value>,
        named: &[(&str, Value)],
    ) -> anyhow::Result<Value> {
        let (reg, _slot) = registry(with_idp);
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
                vec![s(IDP_PROVIDER)],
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
            ParamType::one_of(["generic", "detect"])
        );
        // The helper names a presenter component: an open set, which the
        // registry checks, so the schema offers no literals for it.
        let helper = field_ty(&presentation_ty(), "helper");
        assert!(helper.literals().is_empty(), "{}", helper.render());

        // `oidc`'s provider is an open set (what plugins declare), so the
        // schema says string and the body checks it. It is optional: without
        // it, the host picks the one available at fetch.
        let defs = definitions(FunctionSlot::new());
        let oidc = defs.iter().find(|d| d.name == "oidc").expect("oidc");
        let provider = &oidc.signature.positional[0];
        assert_eq!(provider.ty, ParamType::String);
        assert_eq!(
            provider.default,
            Some(Value::Null()),
            "provider is optional"
        );
        for ok in [IDP_PROVIDER, "generic"] {
            call("oidc", vec![s(ok)], &[]).unwrap_or_else(|e| panic!("{ok:?}: {e:#}"));
        }
    }

    /// G8: `oidc("<provider>")` is the function the plugin declaring that
    /// provider registered, called with every non-null named argument and no
    /// positional. `generic` stays the builtin `oidc` source.
    #[test]
    fn oidc_calls_the_declared_provider_function_with_its_arguments() {
        let want = s("$U&audience=sts.amazonaws.com&hint=h&when=ci");
        let got = call(
            "oidc",
            vec![s(IDP_PROVIDER)],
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
        assert_eq!(m.get("kind"), Some(&s("http")));
        assert_eq!(m.get("url"), Some(&want));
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

    /// G8: a provider no registered plugin declares fails at the call with
    /// the generic text, listing the providers there are; the auth plugin
    /// maps no name to a plugin. `generic` needs no plugin.
    #[test]
    fn oidc_without_a_declaring_plugin_lists_the_providers() {
        let err = call_in(false, "oidc", vec![s(IDP_PROVIDER)], &[]).expect_err("refused");
        let msg = format!("{err:#}");
        for want in [
            "no configured plugin provides the identity-token provider \"fixture_ci\"",
            "the providers are generic.",
            "heph tool plugins",
        ] {
            assert!(msg.contains(want), "{want:?} missing from: {msg}");
        }
        let err = call_in(true, "oidc", vec![s("nope")], &[]).expect_err("refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("the providers are generic, fixture_ci."),
            "{msg}"
        );
        call_in(false, "oidc", vec![s("generic")], &[]).expect("generic needs no plugin");
    }

    /// A bare `oidc(...)` lists every provider that declares when it is
    /// available — builtins first, then plugins' — each as exactly the source
    /// naming it returns, and reads nothing of the host: the host picks at
    /// fetch. With one available it is that provider's source, labelled as
    /// detected and keyed as the named one; with none or several, it says why.
    #[test]
    fn a_bare_oidc_detects_its_provider_at_fetch() {
        use super::super::source::{SourceDecl, SourceKind};
        let named = [("audience", s("sts.amazonaws.com")), ("when", s("ci"))];
        let bare = call("oidc", vec![], &named).expect("bare");
        let detect = SourceDecl::parse(&bare).expect("parses");
        let SourceKind::Detect { candidates } = &detect.kind else {
            panic!("not a detecting source: {detect:?}");
        };
        let providers: Vec<&str> = candidates.iter().map(|c| c.provider.as_str()).collect();
        assert_eq!(providers, ["generic", IDP_PROVIDER]);
        for c in candidates {
            let alone = call("oidc", vec![s(&c.provider)], &named).expect("named");
            assert_eq!(
                c.source,
                SourceDecl::parse(&alone).expect("parses"),
                "{}",
                c.provider
            );
        }
        assert_eq!(detect.label(), "oidc(detect: generic, fixture_ci)");
        let no_files = |_: &std::path::Path| false;

        // One available: that provider's source, with the named key.
        let env = |n: &str| (n == IDP_ENV).then(|| "1".to_string());
        assert_eq!(detect.undetected(&env, &no_files), None);
        let picked = detect.clone().detect(&env, &no_files);
        assert_eq!(picked.detected.as_deref(), Some(IDP_PROVIDER));
        assert!(
            picked.label().ends_with(" (detected fixture_ci)"),
            "{}",
            picked.label()
        );
        assert_eq!(
            serde_json::to_string(&picked).expect("key"),
            serde_json::to_string(&candidates[1].source).expect("key"),
            "the resolution key is the named source's"
        );

        // None: each provider with what it needs.
        let unset = |_: &str| None;
        let none = detect.undetected(&unset, &no_files).expect("none");
        assert!(!none.ambiguous);
        assert_eq!(
            none.reason,
            "no identity-token provider is available here: `generic` needs `HEPH_OIDC_TOKEN` \
             set, or `HEPH_OIDC_TOKEN_FILE` set; `fixture_ci` needs `FIXTURE_ID_TOKEN` set"
        );
        assert_eq!(
            detect.clone().detect(&unset, &no_files),
            detect,
            "kept as it is"
        );

        // Several: refused, naming them.
        let all = |_: &str| Some("1".to_string());
        let several = detect.undetected(&all, &no_files).expect("several");
        assert!(several.ambiguous);
        assert!(
            several.reason.contains(
                "several identity-token providers are available here (`generic`, `fixture_ci`)"
            ) && several.reason.contains(
                "name one, as in `heph.auth.oidc(\"generic\", …)`, or `\"fixture_ci\"` in its place"
            ),
            "{}",
            several.reason
        );
        assert_eq!(detect.clone().detect(&all, &no_files), detect);

        // Only the configured plugins' providers are candidates.
        let only_builtin = call_in(false, "oidc", vec![], &[]).expect("bare");
        let d = SourceDecl::parse(&only_builtin).expect("parses");
        assert_eq!(d.label(), "oidc(detect: generic)");
        // A bad provider name is still refused.
        call("oidc", vec![s("nope")], &[]).expect_err("an unknown provider is refused");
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
            (
                "azure_workload",
                vec![],
                vec![("client_id", s("c")), ("tenant_id", s("t"))],
            ),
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
        let err = call("netrc", vec![], &[]).expect_err("must fail");
        assert!(
            format!("{err:#}").contains("`machines` is required"),
            "{err:#}"
        );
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
