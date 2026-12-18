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

use super::presenters::urlencode;
use anyhow::Context as _;
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, CommandRequest, CredentialSource, FieldMap, FieldRef, ProbeOutcome, SourceContext,
    Yield,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const GHA_OIDC_URL: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
const GHA_OIDC_TOKEN: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";
const GENERIC_OIDC_TOKEN: &str = "HEPH_OIDC_TOKEN";
const GENERIC_OIDC_TOKEN_FILE: &str = "HEPH_OIDC_TOKEN_FILE";

/// Every builtin source kind, for the engine to register under `auth`.
pub fn sources() -> Vec<Arc<dyn CredentialSource>> {
    vec![
        Arc::new(Env),
        Arc::new(File),
        Arc::new(Exec),
        Arc::new(Passthrough),
        Arc::new(Oidc),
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
fn expand_home(ctx: &dyn SourceContext, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = ctx.env("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Whether the text is read raw, as `${value}`: no field map names a JSON
/// path and nothing names an expiry. Literals alone leave it raw (D21), so
/// `fields = {"username": heph.auth.literal("AWS")}` over a command printing
/// a bare token yields `value` and `username`.
fn reads_raw(fields: &FieldMap, expires: Option<&str>) -> bool {
    expires.is_none() && !fields.values().any(|r| matches!(r, FieldRef::Path(_)))
}

/// What a raw text or a field map yields: its keys, plus `value` when the
/// text is read raw.
fn text_yield(fields: &FieldMap, expires: Option<&String>) -> Yield {
    let mut out: BTreeSet<String> = fields.keys().cloned().collect();
    if reads_raw(fields, expires.map(String::as_str)) {
        out.insert(RAW_FIELD.to_string());
    }
    Yield::Fields(out)
}

/// The field a raw text lands in.
const RAW_FIELD: &str = "value";

struct Env;

#[derive(Deserialize)]
struct EnvConfig {
    names: Vec<String>,
}

#[async_trait::async_trait]
impl CredentialSource for Env {
    fn name(&self) -> &str {
        "env"
    }

    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield> {
        let cfg: EnvConfig = self::config("env", config)?;
        Ok(Yield::Fields(
            cfg.names.iter().map(|n| env_field_name(n)).collect(),
        ))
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
        for n in &cfg.names {
            let v = ctx
                .env(n)
                .ok_or_else(|| anyhow::anyhow!("{n} is unset — the probe said it was set"))?;
            fields.insert(env_field_name(n), v);
        }
        Ok(Acquired::Material(Material {
            fields,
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
}

#[async_trait::async_trait]
impl CredentialSource for File {
    fn name(&self) -> &str {
        "file"
    }

    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield> {
        let cfg: FileConfig = self::config("file", config)?;
        Ok(text_yield(&cfg.fields, cfg.expires.as_ref()))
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
        material_from_text(&body, &cfg.fields, cfg.expires.as_deref()).map(Acquired::Material)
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
}

#[async_trait::async_trait]
impl CredentialSource for Exec {
    fn name(&self) -> &str {
        "exec"
    }

    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield> {
        let cfg: ExecConfig = self::config("exec", config)?;
        Ok(text_yield(&cfg.fields, cfg.expires.as_ref()))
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
        let program = cfg.run.first().cloned().unwrap_or_default();
        let env = super::source::render_exec_env(&cfg.env, ctx.root())?;
        let argv = super::source::render_exec_run(&cfg.run, &cfg.tools, ctx.root())?;
        let out = ctx
            .run_command(CommandRequest {
                argv,
                env,
                runner: cfg.runner.clone(),
                timeout: Duration::from_millis(cfg.timeout_ms),
            })
            .await?;
        material_from_stdout(&program, out.stdout, &cfg.fields, cfg.expires.as_deref())
            .map(Acquired::Material)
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
    fields: &FieldMap,
    expires: Option<&str>,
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
    material_from_text(&stdout, fields, expires)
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
    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield> {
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
    audience: String,
}

#[async_trait::async_trait]
impl CredentialSource for Oidc {
    fn name(&self) -> &str {
        "oidc"
    }

    fn yields(&self, _config: &serde_json::Value) -> anyhow::Result<Yield> {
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
            "github_actions" => unset(GHA_OIDC_URL).then(|| format!("{GHA_OIDC_URL} unset")),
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
        let token = mint_oidc_token(ctx, &cfg.provider, &cfg.audience).await?;
        Ok(Acquired::Material(Material {
            fields: BTreeMap::from([("id_token".to_string(), token)]),
            ..Material::default()
        }))
    }
}

/// Mint a workload-identity token from the CI provider's own endpoint.
async fn mint_oidc_token(
    ctx: &dyn SourceContext,
    provider: &str,
    audience: &str,
) -> anyhow::Result<String> {
    match provider {
        "github_actions" => {
            let url = ctx.env(GHA_OIDC_URL).ok_or_else(|| {
                anyhow::anyhow!(
                    "{GHA_OIDC_URL} is unset — add `permissions: {{ id-token: write }}` to the job"
                )
            })?;
            let token = ctx.env(GHA_OIDC_TOKEN).ok_or_else(|| {
                anyhow::anyhow!("{GHA_OIDC_TOKEN} is unset — the OIDC endpoint needs it")
            })?;
            let url = if audience.is_empty() {
                url
            } else {
                format!(
                    "{url}{}audience={}",
                    if url.contains('?') { "&" } else { "?" },
                    urlencode(audience)
                )
            };
            let body: String = hcore::blocking::run(move || {
                let resp = reqwest::blocking::Client::new()
                    .get(&url)
                    .bearer_auth(&token)
                    .send()
                    .context("call the OIDC endpoint")?;
                let status = resp.status();
                let text = resp.text().context("read the OIDC response")?;
                if !status.is_success() {
                    anyhow::bail!("the OIDC endpoint answered {status}");
                }
                anyhow::Ok(text)
            })
            .await?;
            let doc: serde_json::Value = serde_json::from_str(&body)
                .context("the OIDC endpoint did not answer with JSON")?;
            doc.get("value")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("the OIDC response carried no `value`"))
        }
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
        other => anyhow::bail!("unknown oidc provider {other:?}"),
    }
}

/// Build material from a source's stdout or a file's contents.
///
/// With no field map the whole text is `${value}` — which is what a command
/// printing a bare token means. With one, the text is JSON and each field is
/// a dotted path into it.
pub fn material_from_text(
    text: &str,
    fields: &FieldMap,
    expires: Option<&str>,
) -> anyhow::Result<Material> {
    // A literal is inserted as written: it is the declaration's, not the
    // source's output.
    let literals = fields.iter().filter_map(|(field, r)| match r {
        FieldRef::Literal { literal } => Some((field.clone(), literal.clone())),
        FieldRef::Path(_) => None,
    });
    if reads_raw(fields, expires) {
        let mut out: BTreeMap<String, String> = literals.collect();
        out.insert(RAW_FIELD.to_string(), text.trim().to_string());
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
    let expires_at = expires
        .and_then(|key| json_path(&doc, key))
        .map(parse_expiry)
        .transpose()?;
    Ok(Material {
        fields: out,
        files: BTreeMap::new(),
        expires_at,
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
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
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
            let err = material_from_stdout("cli", stdout, &fields, expires).expect_err(what);
            for text in [format!("{err:#}"), format!("{err:?}")] {
                assert!(!text.contains(CANARY), "{what}: {text}");
            }
        }
        // The non-UTF-8 case names the offset, not the bytes.
        let err = material_from_stdout("cli", non_utf8, &fields, None).expect_err("not UTF-8");
        assert!(
            format!("{err:#}").contains(&format!("from byte {}", CANARY.len())),
            "{err:#}"
        );
    }

    #[test]
    fn no_field_map_means_the_whole_text_is_one_field() {
        let m = material_from_text("  tok-123\n", &FieldMap::new(), None).expect("parse");
        assert_eq!(m.fields.get("value").map(String::as_str), Some("tok-123"));
    }

    /// D21: a literal is inserted as written; with literals only, the text
    /// stays raw.
    #[test]
    fn a_literal_is_inserted_as_written() {
        let fields = FieldMap::from([("username".to_string(), literal("AWS"))]);
        let m = material_from_text("  tok-123\n", &fields, None).expect("parse");
        assert_eq!(m.fields.get("value").map(String::as_str), Some("tok-123"));
        assert_eq!(m.fields.get("username").map(String::as_str), Some("AWS"));
        assert_eq!(
            text_yield(&fields, None),
            Yield::Fields(BTreeSet::from(["username".into(), "value".into()]))
        );

        let mut fields = paths(&[("token", "Token")]);
        fields.insert("username".to_string(), literal("AWS"));
        let m = material_from_text(r#"{"Token":"t"}"#, &fields, None).expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        assert_eq!(m.fields.get("username").map(String::as_str), Some("AWS"));
        assert!(!m.fields.contains_key("value"), "{:?}", m.fields.keys());
    }

    #[test]
    fn a_field_map_picks_dotted_json_paths() {
        let m = material_from_text(
            r#"{"data":{"token":"t"},"lease_duration":3600}"#,
            &paths(&[("token", "data.token")]),
            Some("lease_duration"),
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
            let err = material_from_text(doc, &paths(&[("token", "s")]), Some(expires))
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
            &paths(&[("secret", "SecretAccessKey")]),
            None,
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
            let err = material_from_text(doc, &paths(&[("token", "creds")]), None)
                .expect_err("a subtree is not a field");
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!("`creds` is {ty}, which is not a credential field")),
                "{err}"
            );
            assert!(!err.contains("s3cr3t"), "the error quoted material: {err}");
        }
    }
}
