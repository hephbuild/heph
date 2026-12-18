//! The auth plugin's builtin source kinds: `env`, `file`, `exec`,
//! `passthrough` and `oidc`, each a [`CredentialSource`] component
//! (`auth.<kind>`). A target source is not here: core resolves it (D25).
//!
//! Each reads its slice of the declaration ([`SourceDecl::config`]) and the
//! host through the [`SourceContext`] it is handed. None spawns a process of
//! its own: `exec` asks the host's `run_command`, which goes through the exec
//! runner (D25).
//!
//! [`SourceDecl::config`]: super::SourceDecl::config

use super::source::{Declared, env_fields, reads_raw, text_raw_field};
use anyhow::Context as _;
use hplugin::credential::source::{
    Acquired, CommandRequest, CredentialSource, FieldMap, FieldRef, MaterialKindDecl, ProbeOutcome,
    SourceContext, Yield,
};
use hplugin::credential::{ExpiryNote, Material};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const GENERIC_OIDC_TOKEN: &str = "HEPH_OIDC_TOKEN";
pub(crate) const GENERIC_OIDC_TOKEN_FILE: &str = "HEPH_OIDC_TOKEN_FILE";

/// Every builtin source kind, for the engine to register under `auth`.
pub fn sources() -> Vec<Arc<dyn CredentialSource>> {
    vec![
        Arc::new(Env),
        Arc::new(File),
        Arc::new(Exec),
        Arc::new(Passthrough),
        Arc::new(Oidc),
        Arc::new(super::requests::Http),
        Arc::new(super::requests::Socket),
    ]
}

fn config<T: for<'de> Deserialize<'de>>(kind: &str, v: &serde_json::Value) -> anyhow::Result<T> {
    serde_json::from_value(v.clone()).with_context(|| format!("read the `{kind}` source"))
}

/// The field an env variable's value lands in: its name, lowercased.
pub fn env_field_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// `~` expansion, because every vendor CLI writes under it and a declaration
/// that had to spell out `/Users/x` would not be portable between a laptop
/// and CI.
pub(super) fn expand_home(ctx: &dyn SourceContext, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = ctx.env("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// How a text source reads what it got: its field map, where its expiry is,
/// and the material kind it declares (D4).
#[derive(Clone, Copy)]
pub struct TextShape<'a> {
    pub fields: &'a FieldMap,
    pub expires: Option<ExpiryAt<'a>>,
    pub declared: Option<Declared<'a>>,
}

/// Where a text source's expiry is: a JSON path to a duration or a timestamp
/// ([`parse_expiry`]), or, for an `http` source only, to a JWT whose `exp` is
/// the expiry ([`jwt_exp`], R-D11).
#[derive(Clone, Copy, Debug)]
pub enum ExpiryAt<'a> {
    Path(&'a str),
    JwtExp(&'a str),
}

impl<'a> ExpiryAt<'a> {
    /// The JSON path, whichever form.
    fn key(self) -> &'a str {
        match self {
            Self::Path(k) | Self::JwtExp(k) => k,
        }
    }
}

impl<'a> TextShape<'a> {
    /// The field a raw text lands in, `None` when the text is JSON.
    fn raw_field(&self) -> anyhow::Result<Option<&'a str>> {
        text_raw_field(
            self.declared,
            self.fields,
            reads_raw(self.fields, self.expires.map(ExpiryAt::key)),
        )
    }

    /// What it yields: the field map's keys, plus the field a raw text
    /// lands in.
    pub(super) fn yields(&self) -> anyhow::Result<Yield> {
        let mut out: BTreeSet<String> = self.fields.keys().cloned().collect();
        if let Some(raw) = self.raw_field()? {
            out.insert(raw.to_string());
        }
        Ok(Yield::Fields(out))
    }
}

/// A source's `ttl` (whole seconds) for material that reports no expiry,
/// counted from now.
pub(super) fn fill_in_ttl(mut material: Material, ttl_secs: Option<u64>) -> Material {
    if material.expires_at.is_none()
        && let Some(ttl) = ttl_secs
    {
        material.expires_at = Some(now_secs().saturating_add(ttl));
        material.expiry_note = Some(ExpiryNote::Ttl);
    }
    material
}

/// A digest of host environment values a source's material derives from
/// ([`Material::env_digest`], D22).
pub(super) fn env_digest<'a>(values: impl IntoIterator<Item = &'a String>) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    for v in values {
        h.update(&u64::try_from(v.len()).unwrap_or(u64::MAX).to_le_bytes());
        h.update(v.as_bytes());
    }
    format!("{:032x}", h.digest128())
}

struct Env;

#[derive(Deserialize)]
struct EnvConfig {
    names: Vec<String>,
    yields: Option<String>,
}

impl EnvConfig {
    /// The material field each variable lands in, its declared kind looked
    /// up among `kinds`.
    fn fields(&self, kinds: &[MaterialKindDecl]) -> anyhow::Result<Vec<String>> {
        env_fields(&self.names, Declared::find(self.yields.as_deref(), kinds)?)
    }
}

#[async_trait::async_trait]
impl CredentialSource for Env {
    fn name(&self) -> &str {
        "env"
    }

    fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let cfg: EnvConfig = self::config("env", config)?;
        Ok(Yield::Fields(cfg.fields(kinds)?.into_iter().collect()))
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: EnvConfig = self::config("env", config)?;
        Ok(cfg
            .names
            .iter()
            .find(|n| ctx.env(n).is_none())
            .map_or(ProbeOutcome::Applies, |n| {
                ProbeOutcome::skip(format!("{n} unset"))
            }))
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: EnvConfig = self::config("env", config)?;
        let mut fields = BTreeMap::new();
        for (n, field) in cfg.names.iter().zip(cfg.fields(ctx.kinds())?) {
            let v = ctx
                .env(n)
                .ok_or_else(|| anyhow::anyhow!("{n} is unset — the probe said it was set"))?;
            fields.insert(field, v);
        }
        // Read from the host environment, so never persisted (D22).
        let env_digest = Some(env_digest(fields.values()));
        Ok(Acquired::Material(Material {
            fields,
            env_digest,
            ..Material::default()
        }))
    }
}

struct File;

#[derive(Deserialize)]
struct FileConfig {
    path: String,
    #[serde(default)]
    fields: FieldMap,
    expires: Option<String>,
    yields: Option<String>,
    ttl: Option<u64>,
}

impl FileConfig {
    fn shape<'a>(&'a self, kinds: &'a [MaterialKindDecl]) -> anyhow::Result<TextShape<'a>> {
        Ok(TextShape {
            fields: &self.fields,
            expires: self.expires.as_deref().map(ExpiryAt::Path),
            declared: Declared::find(self.yields.as_deref(), kinds)?,
        })
    }
}

#[async_trait::async_trait]
impl CredentialSource for File {
    fn name(&self) -> &str {
        "file"
    }

    fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let cfg: FileConfig = self::config("file", config)?;
        cfg.shape(kinds)?.yields()
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: FileConfig = self::config("file", config)?;
        let p = expand_home(ctx, &cfg.path);
        Ok(if p.exists() {
            ProbeOutcome::Applies
        } else {
            ProbeOutcome::skip(format!("{} does not exist", p.display()))
        })
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: FileConfig = self::config("file", config)?;
        let p = expand_home(ctx, &cfg.path);
        let body = std::fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
        let material = material_from_text(&body, cfg.shape(ctx.kinds())?)?;
        Ok(Acquired::Material(fill_in_ttl(material, cfg.ttl)))
    }
}

struct Exec;

#[derive(Deserialize)]
struct ExecConfig {
    run: Vec<String>,
    #[serde(default)]
    fields: FieldMap,
    expires: Option<String>,
    runner: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    timeout_ms: u64,
    yields: Option<String>,
    ttl: Option<u64>,
    #[serde(default)]
    fallback: Option<ExecFallbackConfig>,
}

/// An `exec` source's `fallback`, as [`super::source::ExecFallback`]
/// serializes it.
#[derive(Deserialize)]
struct ExecFallbackConfig {
    run: Vec<String>,
    #[serde(default)]
    fields: FieldMap,
    expires: Option<String>,
    ttl: Option<u64>,
}

impl ExecConfig {
    fn shape<'a>(&'a self, kinds: &'a [MaterialKindDecl]) -> anyhow::Result<TextShape<'a>> {
        Ok(TextShape {
            fields: &self.fields,
            expires: self.expires.as_deref().map(ExpiryAt::Path),
            declared: Declared::find(self.yields.as_deref(), kinds)?,
        })
    }

    /// The fallback's shape: its own field map and expiry, the source's kind.
    fn fallback_shape<'a>(
        &'a self,
        fallback: &'a ExecFallbackConfig,
        kinds: &'a [MaterialKindDecl],
    ) -> anyhow::Result<TextShape<'a>> {
        Ok(TextShape {
            fields: &fallback.fields,
            expires: fallback.expires.as_deref().map(ExpiryAt::Path),
            declared: Declared::find(self.yields.as_deref(), kinds)?,
        })
    }

    /// Run `argv` and read its stdout as `shape`, `ttl` filling in a missing
    /// expiry.
    async fn run_one(
        &self,
        ctx: &dyn SourceContext,
        argv: &[String],
        env: Vec<(String, String)>,
        shape: TextShape<'_>,
        ttl: Option<u64>,
    ) -> anyhow::Result<Material> {
        let program = argv.first().map(String::as_str).unwrap_or_default();
        let out = ctx
            .run_command(CommandRequest {
                argv: super::source::render_exec_run(argv, &self.tools, ctx.root())?,
                env,
                runner: self.runner.clone(),
                timeout: Duration::from_millis(self.timeout_ms),
            })
            .await?;
        let material = material_from_stdout(program, out.stdout, shape)?;
        Ok(fill_in_ttl(material, ttl))
    }
}

/// The names a [`Yield`] holds, for a message.
fn yield_names(y: &Yield) -> String {
    match y {
        Yield::Fields(f) | Yield::Files(f) => f.iter().cloned().collect::<Vec<_>>().join(", "),
        Yield::Deferred => "a kind known at acquire".to_string(),
    }
}

#[async_trait::async_trait]
impl CredentialSource for Exec {
    fn name(&self) -> &str {
        "exec"
    }

    fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let cfg: ExecConfig = self::config("exec", config)?;
        let own = cfg.shape(kinds)?.yields()?;
        if let Some(fallback) = &cfg.fallback {
            let theirs = cfg.fallback_shape(fallback, kinds)?.yields()?;
            if theirs != own {
                anyhow::bail!(
                    "an `exec` source's `fallback` must yield what its `run` does: `run` yields \
                     {} and `fallback` yields {}",
                    yield_names(&own),
                    yield_names(&theirs)
                );
            }
        }
        Ok(own)
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: ExecConfig = self::config("exec", config)?;
        let program = cfg.run.first().map(String::as_str).unwrap_or_default();
        Ok(ctx
            .resolves(program, cfg.runner.as_deref())
            .await?
            .map_or(ProbeOutcome::Applies, ProbeOutcome::skip))
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: ExecConfig = self::config("exec", config)?;
        let env = super::source::render_exec_env(&cfg.env, ctx.root())?;
        let own = cfg
            .run_one(ctx, &cfg.run, env.clone(), cfg.shape(ctx.kinds())?, cfg.ttl)
            .await;
        let (err, fallback) = match (own, &cfg.fallback) {
            (Ok(material), _) => return Ok(Acquired::Material(material)),
            (Err(e), Some(fallback)) if !hplugin::error::is_cancelled(&e) => (e, fallback),
            (Err(e), _) => return Err(e),
        };
        let program = cfg.run.first().map(String::as_str).unwrap_or_default();
        let fallback_program = fallback.run.first().map(String::as_str).unwrap_or_default();
        // Debug, not warn: the fallback is the declaration's own answer to
        // this failure, and the material it yields is as good. The error
        // never holds stdout (`material_from_stdout`'s errors name no byte).
        tracing::debug!(
            program,
            fallback = fallback_program,
            reason = %format_args!("{err:#}"),
            "the exec source's command failed or printed nothing it could read; running its \
             fallback"
        );
        let material = cfg
            .run_one(
                ctx,
                &fallback.run,
                env,
                cfg.fallback_shape(fallback, ctx.kinds())?,
                fallback.ttl.or(cfg.ttl),
            )
            .await
            .with_context(|| {
                format!(
                    "`{program}` failed ({err:#}), and so did its fallback `{fallback_program}`"
                )
            })?;
        Ok(Acquired::Material(material))
    }
}

/// Build material from a credential command's stdout.
///
/// No error quotes stdout or holds it (D35, E8): text that is not UTF-8 is
/// reported by the offset it stops being UTF-8 at, never by its bytes (a
/// `FromUtf8Error` holds them).
fn material_from_stdout(
    program: &str,
    stdout: Vec<u8>,
    shape: TextShape<'_>,
) -> anyhow::Result<Material> {
    let stdout = String::from_utf8(stdout).map_err(|e| {
        anyhow::anyhow!(
            "`{program}` printed something that is not UTF-8 (from byte {})",
            e.utf8_error().valid_up_to()
        )
    })?;
    // A command that succeeded and printed nothing has no credential to
    // give: refused here, rather than presented as an empty value a
    // consumer finds out about from a server's refusal.
    if stdout.trim().is_empty() {
        anyhow::bail!("`{program}` printed nothing");
    }
    material_from_text(&stdout, shape)
}

struct Passthrough;

#[derive(Deserialize)]
struct PassthroughConfig {
    paths: BTreeMap<String, String>,
    #[serde(default)]
    login: Vec<Vec<String>>,
}

#[async_trait::async_trait]
impl CredentialSource for Passthrough {
    fn name(&self) -> &str {
        "passthrough"
    }

    /// Checked at acquire (E2, I14): what a passthrough exposes is whatever
    /// its tool's sign-in wrote, known once the paths are read.
    fn yields(&self, config: &serde_json::Value, _: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        let _cfg: PassthroughConfig = self::config("passthrough", config)?;
        Ok(Yield::Deferred)
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: PassthroughConfig = self::config("passthrough", config)?;
        // What a passthrough exposes is what its tool's sign-in writes, so a
        // missing path is the one skip its `login` repairs.
        Ok(cfg
            .paths
            .values()
            .map(|p| expand_home(ctx, p))
            .find(|p| !p.exists())
            .map_or(ProbeOutcome::Applies, |p| ProbeOutcome::Skip {
                reason: format!("{} does not exist", p.display()),
                sign_in_repairs: !cfg.login.is_empty(),
            }))
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: PassthroughConfig = self::config("passthrough", config)?;
        let mut files = BTreeMap::new();
        for (name, path) in &cfg.paths {
            let p = expand_home(ctx, path);
            if !p.exists() {
                anyhow::bail!("{} does not exist", p.display());
            }
            files.insert(name.clone(), p);
        }
        Ok(Acquired::Material(Material {
            files,
            ..Material::default()
        }))
    }
}

struct Oidc;

#[derive(Deserialize)]
struct OidcConfig {
    provider: String,
}

#[async_trait::async_trait]
impl CredentialSource for Oidc {
    fn name(&self) -> &str {
        "oidc"
    }

    fn yields(&self, _: &serde_json::Value, _: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        Ok(Yield::Fields(BTreeSet::from(["id_token".to_string()])))
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: OidcConfig = self::config("oidc", config)?;
        let unset = |n: &str| ctx.env(n).is_none();
        let reason = match cfg.provider.as_str() {
            "generic" => (unset(GENERIC_OIDC_TOKEN) && unset(GENERIC_OIDC_TOKEN_FILE)).then(|| {
                format!("neither {GENERIC_OIDC_TOKEN} nor {GENERIC_OIDC_TOKEN_FILE} is set")
            }),
            other => Some(format!("unknown oidc provider {other:?}")),
        };
        Ok(reason.map_or(ProbeOutcome::Applies, ProbeOutcome::skip))
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: OidcConfig = self::config("oidc", config)?;
        let token = mint_oidc_token(ctx, &cfg.provider)?;
        // Minted from the job's environment, so never persisted (D22).
        let env_digest = Some(env_digest([&token]));
        Ok(Acquired::Material(Material {
            fields: BTreeMap::from([("id_token".to_string(), token)]),
            env_digest,
            ..Material::default()
        }))
    }
}

/// The workload-identity token the CI provider left for heph. GitHub
/// Actions' minting is the `gh` plugin's `actions_id_token`, an `http`
/// source (D7, I16).
fn mint_oidc_token(ctx: &dyn SourceContext, provider: &str) -> anyhow::Result<String> {
    match provider {
        // A token some other CI provider already put where heph can find it.
        // Deliberately generic: the alternative is a provider list with no end.
        "generic" => {
            if let Some(t) = ctx.env(GENERIC_OIDC_TOKEN) {
                return Ok(t);
            }
            let path = ctx.env(GENERIC_OIDC_TOKEN_FILE).ok_or_else(|| {
                anyhow::anyhow!("neither {GENERIC_OIDC_TOKEN} nor {GENERIC_OIDC_TOKEN_FILE} is set")
            })?;
            std::fs::read_to_string(&path)
                .map(|s| s.trim().to_string())
                .with_context(|| format!("read {path}"))
        }
        other => anyhow::bail!(
            "unknown oidc provider {other:?}: an `oidc` source mints only `generic`; a provider \
             a plugin registers mints through its function, which `heph.auth.oidc({other:?})` \
             calls"
        ),
    }
}

/// Build material from a source's stdout or a file's contents.
///
/// With no field map the whole text is `${value}` — which is what a command
/// printing a bare token means. With one, the text is JSON and each field is
/// a dotted path into it.
pub fn material_from_text(text: &str, shape: TextShape<'_>) -> anyhow::Result<Material> {
    let TextShape {
        fields, expires, ..
    } = shape;
    // A literal is inserted as written: it is the declaration's, not the
    // source's output.
    let literals = fields.iter().filter_map(|(field, r)| match r {
        FieldRef::Literal { literal } => Some((field.clone(), literal.clone())),
        FieldRef::Path(_) => None,
    });
    if let Some(raw) = shape.raw_field()? {
        let mut out: BTreeMap<String, String> = literals.collect();
        out.insert(raw.to_string(), text.trim().to_string());
        return Ok(Material {
            fields: out,
            ..Material::default()
        });
    }
    let doc: serde_json::Value = serde_json::from_str(text.trim()).context(
        "the source printed something that is not JSON, but `fields`/`expires` name JSON keys",
    )?;
    let mut out: BTreeMap<String, String> = literals.collect();
    for (field, key) in fields.iter().filter_map(|(f, r)| match r {
        FieldRef::Path(p) => Some((f, p)),
        FieldRef::Literal { .. } => None,
    }) {
        let v = json_path(&doc, key)
            .ok_or_else(|| anyhow::anyhow!("the source's JSON has no `{key}`"))?;
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            // Names the JSON type only: the value is the source's output, and
            // an object or array under a credential key holds material (I7).
            other => anyhow::bail!(
                "`{key}` is {}, which is not a credential field",
                json_type(other)
            ),
        };
        out.insert(field.clone(), s);
    }
    let mut expiry_note = None;
    let expires_at = match expires {
        None => None,
        Some(ExpiryAt::Path(key)) => json_path(&doc, key).map(parse_expiry).transpose()?,
        Some(ExpiryAt::JwtExp(key)) => {
            let token = json_path(&doc, key).and_then(serde_json::Value::as_str);
            match token
                .ok_or(NoJwtExp::NotAString)
                .and_then(|t| jwt_exp(t, now_secs()))
            {
                Ok(at) => {
                    expiry_note = Some(ExpiryNote::JwtExp);
                    Some(at)
                }
                // A snapshot rather than a failure: the token is still the
                // credential, it just says nothing usable about when it
                // ends (R-D11). The reason names no byte of the token.
                Err(reason) => {
                    tracing::warn!(
                        field = key,
                        %reason,
                        "the source's JWT gives no usable `exp`, so its material has no expiry"
                    );
                    expiry_note = Some(ExpiryNote::NoJwtExp(reason));
                    None
                }
            }
        }
    };
    Ok(Material {
        fields: out,
        expires_at,
        expiry_note,
        ..Material::default()
    })
}

/// A JSON value's type, as an error names it in place of the value.
pub fn json_type(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// A dotted path into a JSON document: `data.token`.
fn json_path<'a>(doc: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    key.split('.').try_fold(doc, |d, part| d.get(part))
}

/// An expiry, as vendors actually report them.
///
/// A number is a **duration in seconds** (Vault's `lease_duration`, OAuth's
/// `expires_in`); a string is an absolute RFC 3339 timestamp (AWS's
/// `Expiration`). Told apart by type, because vendors do both and a
/// declaration should not have to say which.
///
/// No error quotes the value: an `expires` path that lands on the wrong field
/// (AWS's `Credentials` rather than `Credentials.Expiration`) holds the
/// source's material (I7). It names the JSON type instead.
pub fn parse_expiry(v: &serde_json::Value) -> anyhow::Result<u64> {
    let now = now_secs();
    match v {
        serde_json::Value::Number(n) => {
            let secs = n.as_u64().ok_or_else(|| {
                anyhow::anyhow!("the expiry is a number that is not a whole number of seconds")
            })?;
            Ok(now.saturating_add(secs))
        }
        serde_json::Value::String(s) => {
            // A string that is all digits is a Unix timestamp, which some tools
            // emit; anything else must be RFC 3339.
            if let Ok(secs) = s.parse::<u64>() {
                return Ok(secs);
            }
            let ts = chrono::DateTime::parse_from_rfc3339(s).context(
                "the expiry is a string that is neither Unix seconds nor an RFC 3339 timestamp",
            )?;
            Ok(ts.timestamp().max(0).cast_unsigned())
        }
        other => anyhow::bail!(
            "the expiry is {}, which is neither a duration nor a timestamp",
            json_type(other)
        ),
    }
}

/// Seconds since the Unix epoch, 0 for a clock before it.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The largest JWT payload [`jwt_exp`] decodes, in bytes: an id_token's
/// claims are well under a kilobyte.
pub const MAX_JWT_PAYLOAD: usize = 16 * 1024;

/// How far ahead a JWT's `exp` may be, in seconds: a year. Anything later is
/// not a short-lived token's expiry, and believing it would keep material
/// forever.
pub const MAX_JWT_LIFETIME: u64 = 365 * 24 * 60 * 60;

/// Why a JWT gave no expiry (R-D11): carried on the material as
/// [`ExpiryNote::NoJwtExp`](hplugin::credential::ExpiryNote::NoJwtExp), so
/// `heph auth explain` can name it.
pub use hplugin::credential::NoJwtExp;

/// A JWT's `exp` claim: the absolute expiry, Unix seconds (R-D11).
///
/// Parsed and **never verified**: the signature is not checked, because the
/// claim only says when to fetch again, never whom to trust. A token that
/// lied about its `exp` would only make heph ask its issuer sooner or later.
/// Anything unusable is an `Err`, which leaves the material without an
/// expiry, never fails the acquire.
pub fn jwt_exp(token: &str, now: u64) -> Result<u64, NoJwtExp> {
    use base64::Engine as _;
    /// base64url, padded or not: RFC 7515 says unpadded, and a lenient
    /// reader costs nothing.
    const B64URL: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let mut segments = token.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(NoJwtExp::NotAJwt);
    };
    // Before decoding, so an oversized segment is never allocated for.
    if payload.len() > MAX_JWT_PAYLOAD.div_ceil(3).saturating_mul(4) {
        return Err(NoJwtExp::TooLarge);
    }
    // Each decoder's own error is dropped: base64's names the offending
    // byte, which is the token's.
    let bytes = B64URL
        .decode(payload)
        .map_err(|_quotes_the_token| NoJwtExp::NotBase64)?;
    if bytes.len() > MAX_JWT_PAYLOAD {
        return Err(NoJwtExp::TooLarge);
    }
    // An object, not a derived struct: serde would read `[exp]` as one.
    let claims: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_quotes_the_token| NoJwtExp::NotJson)?;
    let exp = claims
        .as_object()
        .ok_or(NoJwtExp::NotJson)?
        .get("exp")
        .filter(|v| !v.is_null())
        .ok_or(NoJwtExp::NoExp)?
        .as_u64()
        .ok_or(NoJwtExp::NotAnInteger)?;
    if exp <= now {
        return Err(NoJwtExp::Past);
    }
    match now.checked_add(MAX_JWT_LIFETIME) {
        Some(limit) if exp <= limit => Ok(exp),
        _ => Err(NoJwtExp::TooFar),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A field map of JSON paths.
    fn paths(pairs: &[(&str, &str)]) -> FieldMap {
        pairs
            .iter()
            .map(|(f, p)| ((*f).to_string(), FieldRef::Path((*p).to_string())))
            .collect()
    }

    fn literal(v: &str) -> FieldRef {
        FieldRef::Literal {
            literal: v.to_string(),
        }
    }

    /// An undeclared source's shape.
    fn shape<'a>(fields: &'a FieldMap, expires: Option<&'a str>) -> TextShape<'a> {
        TextShape {
            fields,
            expires: expires.map(ExpiryAt::Path),
            declared: None,
        }
    }

    /// The registered kinds these tests look a declared kind up among.
    fn kinds() -> &'static [MaterialKindDecl] {
        static KINDS: std::sync::LazyLock<Vec<MaterialKindDecl>> =
            std::sync::LazyLock::new(super::super::source::test_kinds);
        &KINDS
    }

    fn declared<'a>(fields: &'a FieldMap, kind: &str) -> TextShape<'a> {
        TextShape {
            fields,
            expires: None,
            declared: Declared::find(Some(kind), kinds()).expect("known"),
        }
    }

    #[test]
    fn a_stdout_parse_error_never_quotes_stdout() {
        const CANARY: &str = "STDOUT-CANARY-SECRET-42";
        let fields = paths(&[("t", "t")]);
        let mut non_utf8 = CANARY.as_bytes().to_vec();
        non_utf8.extend_from_slice(&[0xff, 0xfe]);
        non_utf8.extend_from_slice(CANARY.as_bytes());
        for (what, stdout, expires) in [
            (
                "malformed JSON",
                format!(r#"{{"t":"{CANARY}""#).into_bytes(),
                None,
            ),
            (
                "trailing text",
                format!(r#"{{"t":"x"}} {CANARY}"#).into_bytes(),
                None,
            ),
            (
                "a missing field",
                format!(r#"{{"other":"{CANARY}"}}"#).into_bytes(),
                None,
            ),
            (
                "a field that is an object",
                format!(r#"{{"t":{{"k":"{CANARY}"}}}}"#).into_bytes(),
                None,
            ),
            (
                "a bad expiry",
                format!(r#"{{"t":"x","e":"{CANARY}"}}"#).into_bytes(),
                Some("e"),
            ),
            ("not UTF-8", non_utf8.clone(), None),
        ] {
            let err = material_from_stdout("cli", stdout, shape(&fields, expires)).expect_err(what);
            for text in [format!("{err:#}"), format!("{err:?}")] {
                assert!(!text.contains(CANARY), "{what}: {text}");
            }
        }
        // The non-UTF-8 case names the offset, not the bytes.
        let err =
            material_from_stdout("cli", non_utf8, shape(&fields, None)).expect_err("not UTF-8");
        assert!(
            format!("{err:#}").contains(&format!("from byte {}", CANARY.len())),
            "{err:#}"
        );
    }

    #[test]
    fn no_field_map_means_the_whole_text_is_one_field() {
        let m = material_from_text("  tok-123\n", shape(&FieldMap::new(), None)).expect("parse");
        assert_eq!(m.fields.get("value").map(String::as_str), Some("tok-123"));
    }

    /// D4: a declared kind puts a raw text in the kind's one field, not in
    /// `value`, and yields that field, so the kind is the one checked.
    #[test]
    fn a_declared_kind_reads_raw_text_into_its_field() {
        let none = FieldMap::new();
        for (kind, field) in [("bearer", "token"), ("id_token", "id_token")] {
            let m = material_from_text("  tok-123\n", declared(&none, kind)).expect("parse");
            assert_eq!(
                m.fields,
                BTreeMap::from([(field.to_string(), "tok-123".to_string())]),
                "{kind}"
            );
            let y = declared(&none, kind).yields().expect("yields");
            assert_eq!(y.kind(kinds()), Some(kind), "{kind}");
        }
        // basic with a literal username: the text is the password.
        let fields = FieldMap::from([("username".to_string(), literal("AWS"))]);
        let m = material_from_text("pw\n", declared(&fields, "basic")).expect("parse");
        assert_eq!(m.fields.get("password").map(String::as_str), Some("pw"));
        assert_eq!(m.fields.get("username").map(String::as_str), Some("AWS"));
        assert!(!m.fields.contains_key("value"));
        // JSON paths that name the kind's field are read as JSON, as always.
        let fields = paths(&[("token", "t")]);
        let m = material_from_text(r#"{"t":"x"}"#, declared(&fields, "bearer")).expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("x"));
    }

    /// A source's `ttl` fills in only for material that reports no expiry.
    #[test]
    fn a_source_ttl_fills_in_only_a_missing_expiry() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        let filled = fill_in_ttl(Material::default(), Some(60)).expires_at;
        assert!(
            filled.is_some_and(|at| (now + 60..=now + 61).contains(&at)),
            "{filled:?}"
        );
        let reported = Material {
            expires_at: Some(7),
            ..Material::default()
        };
        let kept = fill_in_ttl(reported, Some(60));
        assert_eq!((kept.expires_at, kept.expiry_note), (Some(7), None));
        assert_eq!(fill_in_ttl(Material::default(), None).expires_at, None);
        assert_eq!(
            fill_in_ttl(Material::default(), Some(60)).expiry_note,
            Some(ExpiryNote::Ttl),
            "explain names where the expiry came from (R-D13)"
        );
    }

    /// D21: a literal is inserted as written; with literals only, the text
    /// stays raw.
    #[test]
    fn a_literal_is_inserted_as_written() {
        let fields = FieldMap::from([("username".to_string(), literal("AWS"))]);
        let m = material_from_text("  tok-123\n", shape(&fields, None)).expect("parse");
        assert_eq!(m.fields.get("value").map(String::as_str), Some("tok-123"));
        assert_eq!(m.fields.get("username").map(String::as_str), Some("AWS"));
        assert_eq!(
            shape(&fields, None).yields().expect("yields"),
            Yield::Fields(BTreeSet::from(["username".into(), "value".into()]))
        );

        let mut fields = paths(&[("token", "Token")]);
        fields.insert("username".to_string(), literal("AWS"));
        let m = material_from_text(r#"{"Token":"t"}"#, shape(&fields, None)).expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        assert_eq!(m.fields.get("username").map(String::as_str), Some("AWS"));
        assert!(!m.fields.contains_key("value"), "{:?}", m.fields.keys());
    }

    #[test]
    fn a_field_map_picks_dotted_json_paths() {
        let m = material_from_text(
            r#"{"data":{"token":"t"},"lease_duration":3600}"#,
            shape(&paths(&[("token", "data.token")]), Some("lease_duration")),
        )
        .expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        let at = m.expires_at.expect("expiry");
        assert!(at > now + 3500 && at <= now + 3600, "got {at}");
    }

    #[test]
    fn a_number_is_a_duration_and_a_string_is_a_timestamp() {
        // Vendors do both, so the type is what tells them apart.
        let abs = parse_expiry(&serde_json::json!("2030-01-01T00:00:00Z")).expect("rfc3339");
        assert_eq!(abs, 1_893_456_000);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        let rel = parse_expiry(&serde_json::json!(60)).expect("duration");
        assert!(rel >= now + 59 && rel <= now + 61);
    }

    /// An `expires` path that lands on the wrong field names its type, never
    /// its content: AWS's `Credentials` object holds the secret (I7).
    #[test]
    fn credential_expiry_error_names_type_only() {
        let doc = r#"{"Credentials":{"SecretAccessKey":"s3cr3t-key","Expiration":"x"},
                      "n":-1.5,"s":"s3cr3t-str"}"#;
        for (expires, wants) in [
            ("Credentials", "the expiry is an object"),
            ("n", "a number that is not a whole number"),
            ("s", "a string that is neither Unix seconds nor an RFC 3339"),
        ] {
            let err = material_from_text(doc, shape(&paths(&[("token", "s")]), Some(expires)))
                .expect_err("not an expiry");
            let err = format!("{err:#}");
            assert!(err.contains(wants), "{expires}: {err}");
            assert!(!err.contains("s3cr3t") && !err.contains("-1.5"), "{err}");
        }
    }

    #[test]
    fn a_missing_field_names_what_the_source_did_yield() {
        let err = material_from_text(
            r#"{"AccessKeyId":"a"}"#,
            shape(&paths(&[("secret", "SecretAccessKey")]), None),
        )
        .expect_err("must fail");
        assert!(format!("{err:#}").contains("SecretAccessKey"), "{err:#}");
    }

    /// A field map pointing at a subtree: the error names the subtree's JSON
    /// type, never its content, which is the source's material (I7).
    #[test]
    fn credential_json_subtree_names_type_only() {
        for (doc, ty) in [
            (r#"{"creds":{"secret":"s3cr3t-obj"}}"#, "an object"),
            (r#"{"creds":["s3cr3t-arr"]}"#, "an array"),
            (r#"{"creds":null}"#, "null"),
        ] {
            let err = material_from_text(doc, shape(&paths(&[("token", "creds")]), None))
                .expect_err("a subtree is not a field");
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!("`creds` is {ty}, which is not a credential field")),
                "{err}"
            );
            assert!(!err.contains("s3cr3t"), "the error quoted material: {err}");
        }
    }

    fn b64(s: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s)
    }

    /// A JWT carrying `claims`, its header and signature arbitrary: neither
    /// is read.
    fn jwt(claims: &str) -> String {
        format!(
            "{}.{}.sig",
            b64(r#"{"alg":"RS256","typ":"JWT"}"#),
            b64(claims)
        )
    }

    /// R-D11: every token shape the `exp` reader meets, and what it makes of
    /// each. Anything but a usable `exp` is "no expiry", never an error that
    /// fails the acquire, and the reason names no byte of the token.
    #[test]
    fn actions_id_token_exp_table() {
        use base64::Engine as _;
        const NOW: u64 = 1_700_000_000;
        let exp = |e: &str| jwt(&format!(r#"{{"sub":"repo:o/r","exp":{e}}}"#));
        let in_an_hour = NOW + 3600;
        let padded = format!(
            "{}.{}.sig",
            b64("{}"),
            // 19 bytes, so the encoding ends in `==`.
            base64::engine::general_purpose::URL_SAFE.encode(format!(r#"{{"exp": {in_an_hour}}}"#))
        );
        assert!(padded.contains('='), "the case must carry padding");
        let over = format!(
            r#"{{"exp":{in_an_hour},"pad":"{}"}}"#,
            "x".repeat(MAX_JWT_PAYLOAD)
        );
        let table: Vec<(&str, String, Result<u64, NoJwtExp>)> = vec![
            (
                "an exp in an hour",
                exp(&in_an_hour.to_string()),
                Ok(in_an_hour),
            ),
            (
                "an unverified signature is accepted",
                format!(
                    "{}.{}.AAAA-forged",
                    b64("{}"),
                    b64(&format!(r#"{{"exp":{in_an_hour}}}"#))
                ),
                Ok(in_an_hour),
            ),
            (
                "an empty signature is accepted",
                format!(
                    "{}.{}.",
                    b64("{}"),
                    b64(&format!(r#"{{"exp":{in_an_hour}}}"#))
                ),
                Ok(in_an_hour),
            ),
            ("padded base64url", padded, Ok(in_an_hour)),
            (
                "exactly a year away",
                exp(&(NOW + MAX_JWT_LIFETIME).to_string()),
                Ok(NOW + MAX_JWT_LIFETIME),
            ),
            (
                "opaque, not a JWT",
                "ghs_0paqueT0ken".to_string(),
                Err(NoJwtExp::NotAJwt),
            ),
            ("empty", String::new(), Err(NoJwtExp::NotAJwt)),
            (
                "two segments",
                format!("{}.{}", b64("{}"), b64(r#"{"exp":1}"#)),
                Err(NoJwtExp::NotAJwt),
            ),
            (
                "five segments (an encrypted JWE)",
                "a.b.c.d.e".to_string(),
                Err(NoJwtExp::NotAJwt),
            ),
            (
                "a non-base64 payload",
                "h.!!not*base64!!.s".to_string(),
                Err(NoJwtExp::NotBase64),
            ),
            (
                "standard, not url-safe, base64",
                "h.+/+/.s".to_string(),
                Err(NoJwtExp::NotBase64),
            ),
            (
                "a payload that is not JSON",
                format!("h.{}.s", b64("not json")),
                Err(NoJwtExp::NotJson),
            ),
            (
                "a payload that is an array",
                format!("h.{}.s", b64(&format!("[{in_an_hour}]"))),
                Err(NoJwtExp::NotJson),
            ),
            (
                "missing exp",
                jwt(r#"{"sub":"repo:o/r"}"#),
                Err(NoJwtExp::NoExp),
            ),
            ("a null exp", exp("null"), Err(NoJwtExp::NoExp)),
            (
                "a float exp",
                exp(&format!("{in_an_hour}.5")),
                Err(NoJwtExp::NotAnInteger),
            ),
            (
                "a float exp with no fraction",
                exp(&format!("{in_an_hour}.0")),
                Err(NoJwtExp::NotAnInteger),
            ),
            (
                "a string exp",
                exp(&format!("\"{in_an_hour}\"")),
                Err(NoJwtExp::NotAnInteger),
            ),
            ("a negative exp", exp("-1"), Err(NoJwtExp::NotAnInteger)),
            (
                "an exp past u64",
                exp("18446744073709551616"),
                Err(NoJwtExp::NotAnInteger),
            ),
            (
                "an exp in the past",
                exp(&(NOW - 1).to_string()),
                Err(NoJwtExp::Past),
            ),
            (
                "an exp of exactly now",
                exp(&NOW.to_string()),
                Err(NoJwtExp::Past),
            ),
            ("an exp of zero", exp("0"), Err(NoJwtExp::Past)),
            (
                "a year and a second away",
                exp(&(NOW + MAX_JWT_LIFETIME + 1).to_string()),
                Err(NoJwtExp::TooFar),
            ),
            (
                "an exp of ~u64::MAX",
                exp(&u64::MAX.to_string()),
                Err(NoJwtExp::TooFar),
            ),
            ("a payload over 16 KiB", jwt(&over), Err(NoJwtExp::TooLarge)),
            (
                "an oversized segment, refused before decoding",
                format!("h.{}.s", "!".repeat(MAX_JWT_PAYLOAD * 2)),
                Err(NoJwtExp::TooLarge),
            ),
        ];
        for (what, token, want) in table {
            assert_eq!(jwt_exp(&token, NOW), want, "{what}");
        }
        // A clock so late that `now + a year` overflows: `checked_add`, and
        // no expiry rather than a wrapped one.
        assert_eq!(
            jwt_exp(&exp(&u64::MAX.to_string()), u64::MAX - 1),
            Err(NoJwtExp::TooFar)
        );
    }

    /// The JWT form read off a source's JSON: a usable `exp` is the expiry;
    /// anything else, a missing field included, is material with no expiry,
    /// never a failed acquire.
    #[test]
    fn a_jwt_exp_field_is_the_expiry_or_none() {
        let fields = paths(&[("id_token", "value")]);
        let shape = TextShape {
            fields: &fields,
            expires: Some(ExpiryAt::JwtExp("value")),
            declared: Declared::find(Some("id_token"), kinds()).expect("known"),
        };
        let at = now_secs() + 600;
        let token = jwt(&format!(r#"{{"exp":{at}}}"#));
        let m = material_from_text(&format!(r#"{{"value":"{token}"}}"#), shape).expect("jwt");
        assert_eq!(m.expires_at, Some(at));
        assert_eq!(m.expiry_note, Some(ExpiryNote::JwtExp));
        assert_eq!(m.fields.get("id_token"), Some(&token));

        // Why there is none rides on the material, typed (R-D13).
        for (body, why) in [
            (r#"{"value":"opaque"}"#.to_string(), NoJwtExp::NotAJwt),
            (
                format!(r#"{{"value":"{}"}}"#, jwt(r#"{"sub":"x"}"#)),
                NoJwtExp::NoExp,
            ),
        ] {
            let m = material_from_text(&body, shape).expect("still material");
            assert_eq!(m.expires_at, None, "{body}");
            assert_eq!(m.expiry_note, Some(ExpiryNote::NoJwtExp(why)), "{body}");
            assert!(m.fields.contains_key("id_token"));
        }
        // A path-named expiry is as reported: no note.
        let reported = material_from_text(
            r#"{"Token":"t","exp":"2099-01-01T00:00:00Z"}"#,
            TextShape {
                fields: &paths(&[("token", "Token")]),
                expires: Some(ExpiryAt::Path("exp")),
                declared: None,
            },
        )
        .expect("reported");
        assert!(reported.expires_at.is_some());
        assert_eq!(reported.expiry_note, None);
        // The JWT under another key than the token's own.
        let other = TextShape {
            expires: Some(ExpiryAt::JwtExp("meta.jwt")),
            ..shape
        };
        let m = material_from_text(
            &format!(r#"{{"value":"t","meta":{{"jwt":"{token}"}}}}"#),
            other,
        )
        .expect("nested");
        assert_eq!(m.expires_at, Some(at));
        let m = material_from_text(r#"{"value":"t","meta":{"jwt":7}}"#, other).expect("not a str");
        assert_eq!(m.expires_at, None);
    }

    /// R-D11's scope: only the `http` source reads a JWT's `exp`. An `exec`
    /// printing an id_token with a perfectly good `exp` gains no expiry from
    /// it, and `{"jwt_exp": …}` on any other text source is refused at the
    /// declaration rather than quietly ignored.
    #[test]
    fn an_exec_id_token_is_not_parsed_for_exp() {
        use hcore::htvalue::Value;
        let s = |v: &str| Value::String(v.to_string());
        let map = |pairs: &[(&str, Value)]| {
            Value::Map(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), v.clone()))
                    .collect(),
            )
        };
        let token = jwt(&format!(r#"{{"exp":{}}}"#, now_secs() + 600));

        // Raw stdout, declared an id_token.
        let decl = super::super::source::SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", Value::List(vec![s("mint")])),
            ("yields", s("id_token")),
        ]))
        .expect("parse");
        let cfg: ExecConfig = config("exec", &decl.config().expect("config")).expect("cfg");
        let m = material_from_text(&token, cfg.shape(kinds()).expect("shape")).expect("raw");
        assert_eq!(m.fields.get("id_token"), Some(&token));
        assert_eq!(m.expires_at, None, "an exec id_token gained an expiry");

        // JSON stdout with a field map: still no implicit expiry.
        let decl = super::super::source::SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", Value::List(vec![s("mint")])),
            ("fields", map(&[("id_token", s("value"))])),
            ("yields", s("id_token")),
        ]))
        .expect("parse");
        let cfg: ExecConfig = config("exec", &decl.config().expect("config")).expect("cfg");
        let m = material_from_text(
            &format!(r#"{{"value":"{token}"}}"#),
            cfg.shape(kinds()).expect("shape"),
        )
        .expect("json");
        assert_eq!(m.expires_at, None, "an exec id_token gained an expiry");

        // The JWT form is refused on every text source but `http`.
        let jwt_exp = map(&[("jwt_exp", s("value"))]);
        for (kind, own) in [
            ("exec", ("run", Value::List(vec![s("mint")]))),
            ("file", ("path", s("/tok.json"))),
            ("socket", ("path", s("/run/tok.sock"))),
        ] {
            let err = super::super::source::SourceDecl::parse(&map(&[
                ("kind", s(kind)),
                own,
                ("fields", map(&[("id_token", s("value"))])),
                ("expires", jwt_exp.clone()),
            ]))
            .expect_err(kind);
            assert!(
                format!("{err:#}").contains("is the `http` source's alone"),
                "{kind}: {err:#}"
            );
        }
    }

    /// An `exec` source's `fallback`: run when its own command fails or
    /// prints something its shape cannot read, never on a cancel, and held
    /// to the kind `run` yields.
    mod exec_fallback {
        use super::*;
        use hcore::htvalue::Value;
        use hplugin::credential::source::CommandOutput;
        use std::path::Path;
        use std::sync::Mutex;

        /// What a scripted command does.
        #[derive(Clone)]
        enum Answer {
            Prints(&'static str),
            Fails,
            Cancelled,
        }

        /// A context whose commands answer by their argv[1], and which
        /// records the argvs it ran.
        struct Ctx {
            answers: Vec<(&'static str, Answer)>,
            ran: Mutex<Vec<Vec<String>>>,
        }

        impl Ctx {
            fn new(answers: &[(&'static str, Answer)]) -> Self {
                Self {
                    answers: answers.to_vec(),
                    ran: Mutex::new(Vec::new()),
                }
            }

            fn ran(&self) -> Vec<String> {
                self.ran
                    .lock()
                    .expect("ran")
                    .iter()
                    .map(|a| a.join(" "))
                    .collect()
            }
        }

        #[async_trait::async_trait]
        impl SourceContext for Ctx {
            fn root(&self) -> &Path {
                Path::new("/ws")
            }
            fn env(&self, _: &str) -> Option<String> {
                None
            }
            fn kinds(&self) -> &[MaterialKindDecl] {
                kinds()
            }
            async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
                Ok(None)
            }
            async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
                self.ran.lock().expect("ran").push(req.argv.clone());
                let sub = req.argv.get(1).map(String::as_str).unwrap_or_default();
                let answer = self
                    .answers
                    .iter()
                    .find(|(k, _)| *k == sub)
                    .map(|(_, a)| a.clone())
                    .unwrap_or(Answer::Fails);
                match answer {
                    Answer::Prints(out) => Ok(CommandOutput {
                        stdout: out.as_bytes().to_vec(),
                    }),
                    Answer::Fails => anyhow::bail!("`{}` exited with status 2", req.argv[0]),
                    Answer::Cancelled => Err(anyhow::Error::new(hplugin::error::CancelledError)),
                }
            }
        }

        fn s(v: &str) -> Value {
            Value::String(v.to_string())
        }

        fn map(pairs: &[(&str, Value)]) -> Value {
            Value::Map(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), v.clone()))
                    .collect(),
            )
        }

        fn argv(a: &[&str]) -> Value {
            Value::List(a.iter().map(|v| s(v)).collect())
        }

        /// A vendor CLI's shape: JSON with a token and its end from `helper`, a
        /// bare token living 5 minutes from `plain`.
        fn source(fallback: Option<Value>) -> serde_json::Value {
            let mut pairs = vec![
                ("kind", s("exec")),
                ("run", argv(&["cli", "helper"])),
                ("fields", map(&[("token", s("credential.access_token"))])),
                ("expires", s("credential.token_expiry")),
                ("yields", s("bearer")),
                ("ttl", s("45m")),
            ];
            if let Some(f) = fallback {
                pairs.push(("fallback", f));
            }
            super::super::super::source::SourceDecl::parse(&map(&pairs))
                .unwrap_or_else(|e| panic!("parse: {e:#}"))
                .config()
                .expect("config")
        }

        fn plain() -> Value {
            map(&[("run", argv(&["cli", "plain"])), ("ttl", s("5m"))])
        }

        const HELPER_OK: &str = r#"{"credential":{"access_token":"from-helper","token_expiry":"2099-01-01T00:00:00Z"}}"#;

        async fn acquire(ctx: &Ctx, cfg: &serde_json::Value) -> anyhow::Result<Material> {
            match Exec.acquire(ctx, cfg).await? {
                Acquired::Material(m) => Ok(m),
                Acquired::NeedsLogin { .. } => anyhow::bail!("an exec source never asks"),
            }
        }

        /// The command works: its token and its reported end, and the
        /// fallback never runs.
        #[tokio::test]
        async fn a_working_command_never_runs_its_fallback() {
            let ctx = Ctx::new(&[
                ("helper", Answer::Prints(HELPER_OK)),
                ("plain", Answer::Prints("from-plain\n")),
            ]);
            let m = acquire(&ctx, &source(Some(plain())))
                .await
                .expect("acquires");
            assert_eq!(
                m.fields.get("token").map(String::as_str),
                Some("from-helper")
            );
            assert_eq!(m.expires_at, Some(4_070_908_800));
            assert_eq!(ctx.ran(), ["cli helper"]);
        }

        /// Each way the command can fail to give a token and an expiry runs
        /// the fallback, whose bare token lives its own `ttl`, not the
        /// source's.
        #[tokio::test]
        async fn every_failure_of_the_command_runs_its_fallback() {
            let broken: [(&str, Answer); 5] = [
                ("exits non-zero", Answer::Fails),
                (
                    "prints garbage",
                    Answer::Prints("Usage: cli helper [--flags]\n"),
                ),
                ("prints nothing", Answer::Prints("")),
                ("prints no token", Answer::Prints(r#"{"credential":{}}"#)),
                (
                    "prints an expiry that does not parse",
                    Answer::Prints(r#"{"credential":{"access_token":"t","token_expiry":"soon"}}"#),
                ),
            ];
            for (case, answer) in broken {
                let ctx = Ctx::new(&[
                    ("helper", answer),
                    ("plain", Answer::Prints("from-plain\n")),
                ]);
                let before = now_secs();
                let m = acquire(&ctx, &source(Some(plain())))
                    .await
                    .unwrap_or_else(|e| panic!("{case}: {e:#}"));
                let after = now_secs();
                assert_eq!(
                    m.fields.get("token").map(String::as_str),
                    Some("from-plain"),
                    "{case}"
                );
                let at = m.expires_at.expect("an expiry");
                assert!(
                    (before + 300..=after + 300).contains(&at),
                    "{case}: expires at {at}, fetched {before}..{after}"
                );
                assert_eq!(ctx.ran(), ["cli helper", "cli plain"], "{case}");
            }
        }

        /// Without a fallback a failure is the source's failure, as before.
        #[tokio::test]
        async fn without_a_fallback_a_failure_is_the_sources() {
            let ctx = Ctx::new(&[("helper", Answer::Fails)]);
            let err = acquire(&ctx, &source(None)).await.expect_err("fails");
            assert!(
                format!("{err:#}").contains("exited with status 2"),
                "{err:#}"
            );
            assert_eq!(ctx.ran(), ["cli helper"]);
        }

        /// A cancel stops the source: the fallback is for a broken command,
        /// not a stopped build.
        #[tokio::test]
        async fn a_cancel_never_runs_the_fallback() {
            let ctx = Ctx::new(&[
                ("helper", Answer::Cancelled),
                ("plain", Answer::Prints("from-plain")),
            ]);
            let err = acquire(&ctx, &source(Some(plain())))
                .await
                .expect_err("cancelled");
            assert!(hplugin::error::is_cancelled(&err), "{err:#}");
            assert_eq!(ctx.ran(), ["cli helper"]);
        }

        /// Both failing names both, and keeps no stdout.
        #[tokio::test]
        async fn both_failing_names_both() {
            const CANARY: &str = "STDOUT-CANARY-SECRET-99";
            let ctx = Ctx::new(&[("helper", Answer::Prints(CANARY)), ("plain", Answer::Fails)]);
            let err = acquire(&ctx, &source(Some(plain())))
                .await
                .expect_err("both fail");
            let msg = format!("{err:#}");
            assert!(msg.contains("its fallback `cli`"), "{msg}");
            assert!(msg.contains("not JSON"), "{msg}");
            assert!(msg.contains("exited with status 2"), "{msg}");
            assert!(!msg.contains(CANARY), "{msg}");
        }

        /// The fallback must yield the kind `run` yields: one reading other
        /// fields is refused when the credential is checked.
        #[test]
        fn a_fallback_yielding_other_fields_is_refused() {
            let other = map(&[
                ("run", argv(&["cli", "plain"])),
                ("fields", map(&[("password", s("p"))])),
            ]);
            // Under a declared kind, the kind's own check names the field.
            let err = Exec
                .yields(&source(Some(other)), kinds())
                .expect_err("refused");
            assert!(format!("{err:#}").contains("`password`"), "{err:#}");
            // Undeclared, a raw fallback yields `value` where `run` yields
            // `token`.
            let mut undeclared = source(Some(plain()));
            undeclared
                .as_object_mut()
                .expect("an object")
                .remove("yields");
            let err = Exec.yields(&undeclared, kinds()).expect_err("refused");
            assert!(
                format!("{err:#}").contains(
                    "must yield what its `run` does: `run` yields token and `fallback` yields value"
                ),
                "{err:#}"
            );
            let ok = Exec
                .yields(&source(Some(plain())), kinds())
                .expect("same kind");
            assert_eq!(ok, Yield::Fields(BTreeSet::from(["token".to_string()])));
        }

        /// The declaration: a fallback is part of the resolution key, a
        /// source without one keeps its key, and a bad fallback is refused
        /// at parse.
        #[test]
        fn the_fallback_is_in_the_key_and_checked_at_parse() {
            let with = source(Some(plain()));
            assert_eq!(
                with["fallback"],
                serde_json::json!({"run": ["cli", "plain"], "fields": {}, "expires": null, "ttl": 300})
            );
            assert!(source(None).get("fallback").is_none());
            for (bad, says) in [
                (map(&[("ttl", s("5m"))]), "needs `run`"),
                (map(&[("run", argv(&[]))]), "non-empty `run`"),
                (
                    map(&[("run", argv(&["cli"])), ("tools", argv(&["//x:y"]))]),
                    "does not take `tools`",
                ),
                (s("cli plain"), "must be a dict"),
                (
                    map(&[("run", argv(&["cli"])), ("ttl", s("0s"))]),
                    "at least 1s",
                ),
            ] {
                let err = super::super::super::source::SourceDecl::parse(&map(&[
                    ("kind", s("exec")),
                    ("run", argv(&["cli", "helper"])),
                    ("fallback", bad),
                ]))
                .expect_err(says);
                assert!(format!("{err:#}").contains(says), "{says}: {err:#}");
            }
        }
    }
}
