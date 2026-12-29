//! The chain: ordered ways to obtain material, and the rule that orders them.
//!
//! > A probe answers **"is this source applicable here?"**, not **"will it
//! > succeed?"**. The first applicable source *is* the source; an acquire failure
//! > is terminal, not a fallthrough.
//!
//! Every reader's first instinct is the opposite, which is why it is written at
//! the top of the module that implements it. It is what makes the ordering
//! meaningful — `oidc` sits above `exec` because on a laptop its probe fails
//! cleanly and on a runner it wins — and it is why `exec`'s probe being merely
//! "the program exists" is sufficient. If a chain fell through on failure, a
//! misconfigured role in CI would silently fall back to whatever ambient identity
//! the runner happened to have, which is precisely the class of accident this
//! feature exists to prevent.

use super::present::{Presentation, str_map, string, strings};
use hcore::htvalue::Value;
use hplugin::credential::CiDetector;
use hplugin::credential::declare::validate_pass_env;
use hplugin::credential::source::{FieldMap, FieldRef, MaterialKindDecl};
use std::collections::BTreeMap;
use std::time::Duration;

/// The key `heph.auth.literal(v)` returns its value under, and the one a
/// literal serializes under in the resolution key (D21). The SDK's, because
/// a vendor plugin's functions write it too.
pub use hplugin::credential::declare::LITERAL_KEY;

/// The field a text read raw lands in when its source declares no kind.
pub const RAW_FIELD: &str = "value";

/// Whether a text source reads its text raw: no field map names a JSON path
/// and nothing names an expiry. Literals alone leave it raw (D21), so
/// `fields = {"username": heph.auth.literal("deploy")}` over a command printing
/// a bare token yields the token and `username`.
pub fn reads_raw(fields: &FieldMap, expires: Option<&str>) -> bool {
    expires.is_none() && !fields.values().any(|r| matches!(r, FieldRef::Path(_)))
}

/// A source's declared material kind, looked up among the registered kinds
/// the host hands every source beside its config (D4, G3): the auth plugin
/// knows none but its own, so the kinds a vendor plugin declares reach a
/// source this way (`CredentialSource::yields`, `SourceContext::kinds`).
#[derive(Clone, Copy, Debug)]
pub struct Declared<'a> {
    /// The declared kind.
    pub kind: &'a MaterialKindDecl,
    /// Every registered kind, which a field name is checked against.
    pub kinds: &'a [MaterialKindDecl],
}

impl<'a> Declared<'a> {
    /// The kind named `yields` among `kinds`, or `None` when it declares
    /// none. A name no registered kind has is refused, listing those that
    /// are.
    pub fn find(
        yields: Option<&str>,
        kinds: &'a [MaterialKindDecl],
    ) -> anyhow::Result<Option<Self>> {
        let Some(name) = yields else {
            return Ok(None);
        };
        let kind = kinds.iter().find(|k| k.name == name).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown material kind {name:?} — a source's `kind` is one of {} (a plugin \
                 declares its own kinds: add its entry to `plugins:`; `heph tool plugin list` lists \
                 the configured plugins)",
                text_kinds(kinds)
            )
        })?;
        Ok(Some(Self { kind, kinds }))
    }

    fn name(&self) -> &'a str {
        self.kind.name.as_str()
    }

    /// Every field the kind may hold, for a message.
    fn holds(&self) -> String {
        self.kind.all_fields().collect::<Vec<_>>().join(", ")
    }

    /// The fields material of the kind must hold.
    fn required(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.kind.fields.iter().map(String::as_str)
    }

    /// The kind against the field names a source declares, by name (D4,
    /// I14): a kind of files is not a text source's kind, and a field that
    /// belongs to another kind would make the material two kinds at once.
    /// Returns the required fields `named` lacks.
    fn missing(&self, named: &[&str]) -> anyhow::Result<Vec<&'a str>> {
        let kind = self.name();
        if self.kind.fields.is_empty() {
            anyhow::bail!(
                "`kind = \"{kind}\"` is what a target or a passthrough yields; a source that \
                 reads text yields fields — declare one of {}",
                text_kinds(self.kinds)
            );
        }
        if let Some((field, other)) = named.iter().find_map(|f| {
            self.kinds
                .iter()
                .find(|k| {
                    k.name != self.kind.name
                        && k.all_fields().any(|g| g == *f)
                        && !self.kind.all_fields().any(|g| g == *f)
                })
                .map(|k| (*f, k.name.as_str()))
        }) {
            anyhow::bail!(
                "the source declares `kind = \"{kind}\"`, but its field `{field}` is {other}'s; \
                 material of kind {kind} holds {}",
                self.holds()
            );
        }
        Ok(self.required().filter(|f| !named.contains(f)).collect())
    }
}

/// The field a raw text lands in for a source that declares `kind` and names
/// `named` itself (its literals): the one field of the kind nothing else
/// supplies. `kind = "bearer"` puts a bare token in `token`; `kind =
/// "basic"` with a literal `username` puts it in `password`.
pub fn declared_raw_field<'a>(kind: Declared<'a>, named: &[&str]) -> anyhow::Result<&'a str> {
    let name = kind.name();
    match kind.missing(named)?.as_slice() {
        [one] => Ok(one),
        [] => anyhow::bail!(
            "the source declares `kind = \"{name}\"` and already names each of its fields ({}), \
             so nothing would read its output",
            kind.required().collect::<Vec<_>>().join(", ")
        ),
        many => anyhow::bail!(
            "the source declares `kind = \"{name}\"`, which needs {}, but its output is read \
             raw and fills only one: map the fields out of JSON with `fields`, or give all but \
             one as `heph.auth.literal(\"…\")`",
            many.join(", ")
        ),
    }
}

/// A source that declares `kind` and names its fields: each field the kind
/// requires must be among them, by name (D4, I14).
pub fn declared_fields_cover(kind: Declared<'_>, named: &[&str]) -> anyhow::Result<()> {
    let missing = kind.missing(named)?;
    if missing.is_empty() {
        return Ok(());
    }
    let name = kind.name();
    anyhow::bail!(
        "the source declares `kind = \"{name}\"`, but names no {}: material of kind {name} \
         holds {}",
        missing.join(", "),
        kind.holds()
    )
}

/// The field a text source's raw text lands in, or `None` when it reads JSON
/// (`raw` false). Undeclared: `value`, as always. Declared: the kind's field
/// ([`declared_raw_field`]), and a JSON source must name every required
/// field ([`declared_fields_cover`]).
pub fn text_raw_field<'a>(
    declared: Option<Declared<'a>>,
    fields: &FieldMap,
    raw: bool,
) -> anyhow::Result<Option<&'a str>> {
    let Some(kind) = declared else {
        return Ok(raw.then_some(RAW_FIELD));
    };
    let named: Vec<&str> = fields.keys().map(String::as_str).collect();
    if raw {
        declared_raw_field(kind, &named).map(Some)
    } else {
        declared_fields_cover(kind, &named).map(|()| None)
    }
}

/// The material field each of an env source's variables lands in, in
/// `names`' order. Undeclared: the name, lowercased. Declared: the same when
/// the lowercased names already are the kind's fields; otherwise one
/// variable is the kind's one field, so `env(["API_TOKEN"], kind =
/// "bearer")` yields `token`.
pub fn env_fields(names: &[String], declared: Option<Declared<'_>>) -> anyhow::Result<Vec<String>> {
    let lowered: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let Some(kind) = declared else {
        return Ok(lowered);
    };
    let named: Vec<&str> = lowered.iter().map(String::as_str).collect();
    let missing = kind.missing(&named)?;
    match (missing.is_empty(), lowered.len()) {
        (true, _) => Ok(lowered),
        (false, 1) => declared_raw_field(kind, &[]).map(|f| vec![f.to_string()]),
        (false, _) => declared_fields_cover(kind, &named).map(|()| lowered),
    }
}

/// Each variable an env source reads, with the material field it lands in:
/// `fields` as written, which must name every field a declared kind requires
/// ([`declared_fields_cover`]), or else `names` through [`env_fields`].
pub fn env_field_pairs(
    names: &[String],
    fields: &BTreeMap<String, String>,
    declared: Option<Declared<'_>>,
) -> anyhow::Result<Vec<(String, String)>> {
    if fields.is_empty() {
        let lands = env_fields(names, declared)?;
        return Ok(names.iter().cloned().zip(lands).collect());
    }
    if let Some(kind) = declared {
        let named: Vec<&str> = fields.keys().map(String::as_str).collect();
        declared_fields_cover(kind, &named)?;
    }
    Ok(fields
        .iter()
        .map(|(field, var)| (var.clone(), field.clone()))
        .collect())
}

/// The variables an env source reads: its `names`, or its `fields`' variables
/// in field order, each once.
pub fn env_vars<'a>(names: &'a [String], fields: &'a BTreeMap<String, String>) -> Vec<&'a str> {
    if !names.is_empty() {
        return names.iter().map(String::as_str).collect();
    }
    let mut vars: Vec<&str> = Vec::with_capacity(fields.len());
    for v in fields.values() {
        if !vars.contains(&v.as_str()) {
            vars.push(v);
        }
    }
    vars
}

/// A declared material kind's name. Which kinds exist is the registry's: the
/// host checks the name when the credential is parsed ([`Declared::find`]).
fn parse_material_kind(v: &Value) -> anyhow::Result<String> {
    let name = string(v, "kind")?;
    if name.is_empty() {
        anyhow::bail!("a source's `kind` names an empty material kind");
    }
    Ok(name)
}

/// The kinds the tests register: the auth plugin's own, and a `keypair` as
/// a plugin declares one.
#[cfg(test)]
pub(crate) fn test_kinds() -> Vec<MaterialKindDecl> {
    let mut kinds: Vec<MaterialKindDecl> = super::presenters::presenters()
        .iter()
        .flat_map(|p| p.declaration().kinds)
        .collect();
    kinds.push(MaterialKindDecl::new(
        "keypair",
        &["key_id", "secret_key"],
        &["session_token"],
    ));
    kinds
}

/// The kinds of `kinds` a text source may declare, for a message.
fn text_kinds(kinds: &[MaterialKindDecl]) -> String {
    kinds
        .iter()
        .filter(|k| !k.fields.is_empty())
        .map(|k| k.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A source's `ttl`: a duration (whole seconds, as the grammar is), at
/// least one second.
fn parse_source_ttl(v: &Value) -> anyhow::Result<Duration> {
    use anyhow::Context as _;
    let raw = string(v, "ttl")?;
    let d = hcore::units::parse_duration(&raw).context("a source's `ttl`")?;
    if d.is_zero() {
        anyhow::bail!("a source's `ttl` must be at least 1s; leave it out for none");
    }
    Ok(d)
}

/// A source `ttl`, in the resolution key, as whole seconds.
fn ser_ttl_secs<S: serde::Serializer>(v: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(d) => s.serialize_some(&d.as_secs()),
        None => s.serialize_none(),
    }
}

/// A `fields` map: each value a JSON path (a string) or a literal
/// (`heph.auth.literal(v)`, the dict `{"literal": v}`).
fn field_map(v: &Value, what: &str) -> anyhow::Result<FieldMap> {
    let Value::Map(m) = v else {
        anyhow::bail!("credential `{what}` must be a dict of field name → JSON path");
    };
    m.iter()
        .map(|(field, v)| {
            let r = match v {
                Value::String(_) | Value::Template(_) => FieldRef::Path(string(v, field)?),
                Value::Map(lit) if lit.len() == 1 => match lit.get(LITERAL_KEY) {
                    Some(v @ (Value::String(_) | Value::Template(_))) => FieldRef::Literal {
                        literal: string(v, field)?,
                    },
                    _ => anyhow::bail!(
                        "credential `{what}`: `{field}` must be a JSON path or \
                         `heph.auth.literal(\"…\")`"
                    ),
                },
                _ => anyhow::bail!(
                    "credential `{what}`: `{field}` must be a JSON path or \
                     `heph.auth.literal(\"…\")`"
                ),
            };
            Ok((field.clone(), r))
        })
        .collect()
}

/// The fixed `when` vocabulary.
///
/// Policy, not logic, and deliberately not an expression language: the moment it
/// becomes one, BUILD files start containing credential-selection programs that
/// nobody can audit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum When {
    /// A CI job: the conventional `CI` variable says so, or a registered CI
    /// detector matches.
    Ci,
    /// One CI system a registered detector recognizes (`ci:<name>`).
    CiProvider(String),
    /// A terminal is attached, so a human could answer a prompt.
    Interactive,
    /// A named host environment variable is set and non-empty.
    Env(String),
    /// `os:linux` / `os:darwin`.
    Os(String),
}

impl When {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s.split_once(':') {
            None => match s {
                "ci" => Self::Ci,
                "interactive" => Self::Interactive,
                other => anyhow::bail!(
                    "unknown `when` value {other:?} — the vocabulary is `ci`, `ci:<name>`, \
                     `interactive`, `env:NAME`, `os:linux`, `os:darwin`. It is deliberately a \
                     fixed list rather than an expression language"
                ),
            },
            Some(("ci", p)) => Self::CiProvider(p.to_string()),
            Some(("env", n)) if !n.is_empty() => Self::Env(n.to_string()),
            Some(("os", o @ ("linux" | "darwin"))) => Self::Os(o.to_string()),
            Some(("os", other)) => {
                anyhow::bail!("unknown `when = \"os:{other}\"` — heph supports linux and darwin")
            }
            Some(_) => anyhow::bail!(
                "unknown `when` value {s:?} — the vocabulary is `ci`, `ci:<name>`, \
                 `interactive`, `env:NAME`, `os:linux`, `os:darwin`"
            ),
        })
    }

    /// `Some(reason)` when this `when` does not hold here, reading the host
    /// environment through `env` (empty is unset) and recognizing CI systems
    /// through the registered `detectors`.
    pub fn unmet(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
        detectors: &[CiDetector],
    ) -> Option<String> {
        match self {
            When::Ci => {
                (!conventional_ci(env) && !detectors.iter().any(|d| d.detects(env))).then(|| {
                    format!("not a CI job: `{CI_ENV}` is unset or false and no CI detector matches")
                })
            }
            When::CiProvider(p) => {
                let Some(d) = detectors.iter().find(|d| d.name == *p) else {
                    return Some(unknown_ci_detector(p, detectors));
                };
                (!d.detects(env)).then(|| match &d.value {
                    Some(v) => format!("not running in {p}: `{}` is not {v:?}", d.env),
                    None => format!("not running in {p}: `{}` is unset", d.env),
                })
            }
            When::Interactive => (!std::io::IsTerminal::is_terminal(&std::io::stderr()))
                .then(|| "no terminal is attached".to_string()),
            When::Env(n) => env(n).is_none().then(|| format!("{n} unset")),
            When::Os(o) => {
                let here = if cfg!(target_os = "macos") {
                    "darwin"
                } else {
                    "linux"
                };
                (here != o).then(|| format!("running on {here}, not {o}"))
            }
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            Self::Ci => "ci".to_string(),
            Self::CiProvider(p) => format!("ci:{p}"),
            Self::Interactive => "interactive".to_string(),
            Self::Env(n) => format!("env:{n}"),
            Self::Os(o) => format!("os:{o}"),
        }
    }
}

/// The variable CI systems conventionally set on every job.
pub const CI_ENV: &str = "CI";

/// Whether the conventional [`CI_ENV`] says this is a CI job: set, non-empty
/// and not `false` (ASCII case folded). Which system it is, the core does not
/// know: `ci:<name>` asks a CI detector a plugin registered.
pub fn conventional_ci(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(CI_ENV).is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("false"))
}

/// `ci:<name>` names no registered CI detector.
fn unknown_ci_detector(name: &str, detectors: &[CiDetector]) -> String {
    let known: Vec<&str> = detectors.iter().map(|d| d.name.as_str()).collect();
    let known = if known.is_empty() {
        "none".to_string()
    } else {
        known.join(", ")
    };
    format!(
        "no registered CI detector `{name}` (registered: {known}); a plugin registers one, and \
         `heph tool plugin list` lists the configured plugins"
    )
}

/// The parse-time check of a `when`: a `ci:<name>` must name a registered
/// detector.
pub fn check_when(when: &When, detectors: &[CiDetector]) -> anyhow::Result<()> {
    if let When::CiProvider(p) = when
        && !detectors.iter().any(|d| d.name == *p)
    {
        anyhow::bail!("`when = \"ci:{p}\"`: {}", unknown_ci_detector(p, detectors));
    }
    Ok(())
}

/// One way to obtain material.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum SourceKind {
    /// Host environment variables. Probes that each is set.
    ///
    /// Named one of two ways, never both: `names`, each landing in the field
    /// [`env_fields`] picks (its name lowercased), or `fields`, material
    /// field → variable, for a variable whose name is not the field's.
    Env {
        /// Left out of the serialization when empty (a `fields` source), so
        /// a `names` source keeps the resolution key it always had.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        names: Vec<String>,
        /// Material field → host variable. Sorted by field, so a map's
        /// iteration order never reaches the key; left out of it when empty.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, String>,
        /// The material kind it declares (D4), as [`SourceKind::Exec`]'s;
        /// one variable then lands in the kind's field ([`env_fields`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        yields: Option<String>,
    },
    /// A file on the host, read raw or picked apart as JSON.
    File {
        path: String,
        /// Material field → a JSON path, or a literal (D21): a path serializes
        /// as the bare string it always did, a literal tagged, so path-only
        /// maps keep their resolution keys.
        fields: FieldMap,
        expires: Option<String>,
        /// As [`SourceKind::Exec`]'s.
        #[serde(skip_serializing_if = "Option::is_none")]
        yields: Option<String>,
        /// As [`SourceKind::Exec`]'s.
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "ser_ttl_secs"
        )]
        ttl: Option<Duration>,
    },
    /// One command whose **stdout** is the credential.
    ///
    /// There is no way to name files this command wrote, because a command that
    /// writes files is a target — see [`SourceKind::Target`].
    Exec {
        run: Vec<String>,
        /// As [`SourceKind::File`]'s.
        fields: FieldMap,
        expires: Option<String>,
        /// A *list* of argvs: some tools keep more than one login store, and
        /// `heph auth login` runs them when the source is stale: skipped by the
        /// probe, or chosen and failing to acquire.
        login: Vec<Vec<String>>,
        /// Where the probe and the command run. Both, necessarily: probing the
        /// host for a program that lives in a devenv shell answers the wrong
        /// question.
        runner: Option<String>,
        /// Targets whose outputs provide the program: built by the engine at
        /// the credential's first fetch, staged into a sandbox the credential
        /// keeps for the engine's life, and put first on `PATH`. With tools,
        /// `run[0]` and every `login` argv[0] must name a file a tool provides,
        /// compared byte for byte; a host binary of the same name is never run.
        /// Each entry is an address, optionally `|output`, relative to the
        /// credential's package. Refused together with `runner`, which owns its
        /// own `PATH`.
        ///
        /// Left out of the serialization when empty, so a source without tools
        /// keeps the resolution key it had before `tools` existed. A tool's
        /// *content* never reaches the key: an upgraded CLI does not force a
        /// re-acquire.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: Vec<String>,
        /// Variables set for the command and its `login`, over the acquire
        /// allowlist. `${workspace}` in a value is the workspace root, so a
        /// source can point a vendor CLI at a config the repository commits
        /// instead of one every user writes by hand. Part of the declaration,
        /// so part of the resolution key: two `env`s never share material.
        /// Left out of the serialization when empty, so a source that sets
        /// none keeps the key (and the cached material) it had before `env`
        /// existed.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        /// Host variables passed to the command, as set where heph acquires,
        /// over the acquire allowlist and under `env`, which wins a name: how
        /// a source picks up a login a variable selects (a profile, a config
        /// directory). Exact names, sorted, each `[A-Za-z_][A-Za-z0-9_]*`.
        ///
        /// The names are part of the declaration; the values reach the
        /// resolution key as a digest keyed with the home's secret
        /// ([`SourceDecl::pass_env_digest`]), so material acquired under one
        /// value is never served under another. Never a target's key. Left
        /// out of the serialization when empty, as `env` is.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        pass_env: Vec<String>,
        /// How long the command may run before it is stopped and the source
        /// fails as timed out: [`EXEC_DEFAULT_TIMEOUT`] unless the source sets
        /// `timeout`. How long to wait does not decide which material the
        /// command yields, so it is never serialized: it reaches no
        /// resolution key, and a source that sets it keeps its cached material.
        #[serde(skip)]
        timeout: std::time::Duration,
        /// The material kind it declares (D4): the kind is then checked by
        /// name, and a raw stdout lands in the kind's one field instead of
        /// `value` ([`text_raw_field`]). Left out of the serialization when
        /// unset, so an undeclared source keeps its resolution key (D8).
        #[serde(skip_serializing_if = "Option::is_none")]
        yields: Option<String>,
        /// How long material that reports no expiry lives, set when it is
        /// acquired, before the credential's own `ttl`, which then fills in
        /// only for sources that set none. Whole seconds in the key, and left
        /// out of it when unset.
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "ser_ttl_secs"
        )]
        ttl: Option<Duration>,
    },
    /// Host paths and variables exposed in place — a CLI's `~/.config/<tool>`.
    /// Nothing is copied into the credential store.
    Passthrough {
        paths: BTreeMap<String, String>,
        login: Vec<Vec<String>>,
    },
    /// A workload-identity token the job's environment carries, read from
    /// `HEPH_OIDC_TOKEN` or the file `HEPH_OIDC_TOKEN_FILE` names. Yields
    /// `${id_token}`.
    Oidc { audience: String },
    /// One `GET` whose response is the credential, read as [`SourceKind::Exec`]
    /// reads stdout: a cloud metadata server, a local token endpoint.
    ///
    /// A source kind a plugin registers, declared as
    /// `{"kind": "<plugin>.<name>", "config": {...}, "tools": [...]}`. A dotted
    /// `kind` is always a component: no builtin kind will ever contain a dot.
    /// Whether it exists is the engine's kind check, as for an unknown
    /// material kind. The config is opaque to core, and keyed with its map
    /// keys sorted recursively ([`CanonicalJson`]), never in whatever order
    /// `serde_json`'s map happens to keep.
    Component {
        component: String,
        config: CanonicalJson,
        /// As [`SourceKind::Exec`]'s: staged and resolved by the host, and
        /// left out of the key when empty.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: Vec<String>,
    },
    /// `$NAME` in `url` and in a header value is a host variable, read at
    /// acquire ([`super::requests`]); material fetched with one is never
    /// persisted (D22). The declaration, templates unexpanded, is the key:
    /// with no `$NAME`, it is the request.
    Http {
        url: String,
        /// Header name → value template. Sorted, so a map's iteration order
        /// never reaches the key; left out of it when empty.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        /// As [`SourceKind::File`]'s.
        fields: FieldMap,
        /// As [`SourceKind::File`]'s, or a JWT's `exp` ([`Expires::JwtExp`]).
        expires: Option<Expires>,
        /// What the probe does beyond checking each `$NAME` is set. It does
        /// not decide which material the request yields: never in the key.
        #[serde(skip)]
        probe: HttpProbe,
        /// How long the request may take: [`REQUEST_DEFAULT_TIMEOUT`] unless
        /// set. Never in the key, as [`SourceKind::Exec`]'s.
        #[serde(skip)]
        timeout: Duration,
        /// As [`SourceKind::Exec`]'s.
        #[serde(skip_serializing_if = "Option::is_none")]
        yields: Option<String>,
        /// As [`SourceKind::Exec`]'s.
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "ser_ttl_secs"
        )]
        ttl: Option<Duration>,
    },
    /// One HTTP request over a Unix socket, whose response is the credential:
    /// a SPIFFE Workload API sidecar, a local broker. No network.
    Socket {
        /// The socket file; `~/` is the home directory, a relative path is
        /// from the workspace root. Under [`SUN_PATH_MAX`] bytes.
        path: String,
        request: SocketRequest,
        /// As [`SourceKind::File`]'s.
        fields: FieldMap,
        expires: Option<String>,
        /// As [`SourceKind::Http`]'s.
        #[serde(skip)]
        timeout: Duration,
        /// As [`SourceKind::Exec`]'s.
        #[serde(skip_serializing_if = "Option::is_none")]
        yields: Option<String>,
        /// As [`SourceKind::Exec`]'s.
        #[serde(
            skip_serializing_if = "Option::is_none",
            serialize_with = "ser_ttl_secs"
        )]
        ttl: Option<Duration>,
    },
    /// A target address.
    ///
    /// The driver of the referenced target decides what this means, so it needs
    /// no syntax of its own: a `credential` target is a delegation, anything else
    /// is a producer whose outputs become material.
    Target { addr: String },
}

/// Where an `http` source reads its material's expiry (R-D11).
///
/// Untagged, so a path serializes as the bare string every `expires` always
/// was: an existing source keeps its resolution key. Only `http` takes the
/// JWT form; every other text source's `expires` is a path, and an `exec`
/// printing an id_token gains no expiry from it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Expires {
    /// A JSON path to a duration or a timestamp
    /// ([`super::sources::parse_expiry`]).
    Path(String),
    /// A JSON path to a JWT whose `exp` claim, parsed and never verified, is
    /// the absolute expiry ([`super::sources::jwt_exp`]). Written
    /// `expires = {"jwt_exp": "value"}`.
    JwtExp { jwt_exp: String },
}

impl Expires {
    /// The JSON path the expiry is read from, whichever form.
    pub fn key(&self) -> &str {
        match self {
            Self::Path(p) | Self::JwtExp { jwt_exp: p } => p,
        }
    }

    /// The form a source's reader takes.
    pub fn at(&self) -> super::sources::ExpiryAt<'_> {
        match self {
            Self::Path(p) => super::sources::ExpiryAt::Path(p),
            Self::JwtExp { jwt_exp } => super::sources::ExpiryAt::JwtExp(jwt_exp),
        }
    }

    /// `expires` as written: a path, or `{"jwt_exp": <path>}`.
    fn parse(v: &Value) -> anyhow::Result<Self> {
        let Value::Map(m) = v else {
            return Ok(Self::Path(string(v, "expires")?));
        };
        match m.get(JWT_EXP_KEY) {
            Some(p) if m.len() == 1 => {
                let jwt_exp = string(p, "expires.jwt_exp")?;
                if jwt_exp.is_empty() {
                    anyhow::bail!("`expires = {{\"jwt_exp\": …}}` names an empty JSON path");
                }
                Ok(Self::JwtExp { jwt_exp })
            }
            _ => {
                let mut keys: Vec<&str> = m.keys().map(String::as_str).collect();
                keys.sort_unstable();
                anyhow::bail!(
                    "a credential source's `expires` is a JSON path, or \
                     `{{\"jwt_exp\": <path>}}` naming a JWT whose `exp` is the expiry; \
                     got a dict with keys {keys:?}"
                )
            }
        }
    }

    /// The path of a source kind that reads no JWT: every text source but
    /// `http` (R-D11).
    fn path_only(e: Option<Self>, kind: &str) -> anyhow::Result<Option<String>> {
        match e {
            None => Ok(None),
            Some(Self::Path(p)) => Ok(Some(p)),
            Some(Self::JwtExp { .. }) => anyhow::bail!(
                "`expires = {{\"jwt_exp\": …}}` is the `http` source's alone; a `{kind}` \
                 source's `expires` is a JSON path to a duration or a timestamp"
            ),
        }
    }
}

/// The key of [`Expires::JwtExp`]'s dict.
const JWT_EXP_KEY: &str = "jwt_exp";

/// What an `http` source's probe does beyond checking that each `$NAME` it
/// reads is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpProbe {
    /// Nothing: no request, no connection. The source applies where its
    /// `when` and its variables say it does.
    #[default]
    None,
    /// A TCP connect to the URL's host and port, bounded
    /// ([`super::requests::CONNECT_PROBE_BOUND`]): for a metadata server that
    /// exists on one host and not another.
    Connect,
}

/// The request a `socket` source sends.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SocketRequest {
    /// `GET` or `POST`.
    pub method: String,
    /// The request path, from `/`.
    pub path: String,
    /// As [`SourceKind::Http`]'s.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// A `POST` body; `$NAME` is a host variable here too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// The methods a `socket` source's request may use.
pub(crate) const SOCKET_METHODS: &[&str] = &["GET", "POST"];

/// The longest Unix socket path a `socket` source may name: `sun_path` is 104
/// bytes on macOS (with its terminating NUL) and 108 on Linux, and the
/// smaller is the budget, so a declaration that works on one works on both.
pub const SUN_PATH_MAX: usize = 104;

/// How long an `http` or `socket` source's request may take when the source
/// sets no `timeout`: a token endpoint answers in milliseconds, and a hung
/// one must fail the source rather than the build's patience.
pub const REQUEST_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The `kind` of an inline source. [`SourceDecl::parse_inline`] matches on this,
/// exhaustively, and a spelling becomes one only through [`InlineKind::ALL`] —
/// the list the schema renders — so the parser cannot accept a kind the schema
/// does not list, nor the schema list one without a parser arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineKind {
    Env,
    File,
    Exec,
    Passthrough,
    Oidc,
    Http,
    Socket,
}

impl InlineKind {
    /// Every kind, in the order the schema lists them.
    pub(crate) const ALL: [InlineKind; 7] = [
        InlineKind::Env,
        InlineKind::File,
        InlineKind::Exec,
        InlineKind::Passthrough,
        InlineKind::Oidc,
        InlineKind::Http,
        InlineKind::Socket,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            InlineKind::Env => "env",
            InlineKind::File => "file",
            InlineKind::Exec => "exec",
            InlineKind::Passthrough => "passthrough",
            InlineKind::Oidc => "oidc",
            InlineKind::Http => "http",
            InlineKind::Socket => "socket",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == s)
    }
}

/// How long an `exec` source's command may run when the source sets no
/// `timeout`: long enough for a vendor CLI that waits on a browser sign-in or
/// a device code, short enough that a hung one fails rather than blocking the
/// build until Ctrl-C.
pub const EXEC_DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

impl SourceKind {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Env { .. } => "env",
            Self::File { .. } => "file",
            Self::Exec { .. } => "exec",
            Self::Passthrough { .. } => "passthrough",
            Self::Oidc { .. } => "oidc",
            Self::Http { .. } => "http",
            Self::Socket { .. } => "socket",
            Self::Target { .. } => "target",
            Self::Component { .. } => "component",
        }
    }
}

/// A component source's config: JSON whose maps serialize with their keys
/// sorted, at every depth, by an explicit sort. `serde_json`'s own map order
/// is a cargo feature away from insertion order (`preserve_order`), and a
/// dependency turning it on would otherwise re-key every component source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalJson(pub serde_json::Value);

impl serde::Serialize for CanonicalJson {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Sorted(&self.0).serialize(s)
    }
}

/// [`CanonicalJson`]'s walk.
struct Sorted<'a>(&'a serde_json::Value);

impl serde::Serialize for Sorted<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap as _, SerializeSeq as _};
        match self.0 {
            serde_json::Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort_unstable();
                let mut map = s.serialize_map(Some(keys.len()))?;
                for k in keys {
                    if let Some(v) = m.get(k) {
                        map.serialize_entry(k, &Sorted(v))?;
                    }
                }
                map.end()
            }
            serde_json::Value::Array(a) => {
                let mut seq = s.serialize_seq(Some(a.len()))?;
                for v in a {
                    seq.serialize_element(&Sorted(v))?;
                }
                seq.end()
            }
            other => other.serialize(s),
        }
    }
}

/// A BUILD value as a component's JSON config. Every string goes through
/// [`string`], which refuses a deferred reference, as every other source
/// field does. A float that is not finite is refused.
fn component_config(v: &Value, what: &str) -> anyhow::Result<serde_json::Value> {
    Ok(match v {
        Value::String(_) | Value::Template(_) => serde_json::Value::String(string(v, what)?),
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::Value::from(*i),
        Value::Uint(u) => serde_json::Value::from(*u),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| anyhow::anyhow!("credential `{what}`: {f} is not a finite number"))?,
        Value::Null() => serde_json::Value::Null,
        Value::List(items) => serde_json::Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| component_config(v, &format!("{what}[{i}]")))
                .collect::<anyhow::Result<_>>()?,
        ),
        Value::Map(m) => serde_json::Value::Object(
            m.iter()
                .map(|(k, v)| Ok((k.clone(), component_config(v, &format!("{what}.{k}"))?)))
                .collect::<anyhow::Result<_>>()?,
        ),
    })
}

/// Whether `kind` names a plugin's component (`<plugin>.<name>`), each half
/// a plugin-style name. A dotted name that is not one is refused, never read
/// as a builtin.
fn component_kind(kind: &str) -> anyhow::Result<Option<&str>> {
    let Some((plugin, name)) = kind.split_once('.') else {
        return Ok(None);
    };
    let ok = |s: &str| {
        s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    if !ok(plugin) || !ok(name) {
        anyhow::bail!(
            "credential source kind {kind:?}: a component kind is `<plugin>.<name>`, each half \
             `[a-z_][a-z0-9_]*`"
        );
    }
    Ok(Some(kind))
}

/// One entry in a credential's chain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceDecl {
    pub kind: SourceKind,
    pub when: Option<When>,
    /// Credentials presented to this source's own acquire subprocess, exactly as
    /// they would be to a consumer. A source that shells out to a secret manager
    /// has to authenticate to the secret manager; this is that, and it costs
    /// nothing new to implement because the acquire subprocess is just another
    /// consumer of the presentation machinery.
    pub credentials: Vec<String>,
    /// Overrides the credential's presentation, for this source only. Required
    /// when two sources yield genuinely different material shapes — a token file
    /// and a key pair are not the same thing.
    pub present: Option<Presentation>,
    /// Shown when this source's probe fails. Every kind ships a default.
    pub hint: Option<String>,
}

impl SourceDecl {
    /// The source component that probes and acquires this source
    /// (`<plugin>.<local>`), or `None` for a target, which core handles.
    pub fn component(&self) -> Option<&str> {
        match &self.kind {
            SourceKind::Component { component, .. } => Some(component),
            SourceKind::Env { .. } => Some("auth.env"),
            SourceKind::File { .. } => Some("auth.file"),
            SourceKind::Exec { .. } => Some("auth.exec"),
            SourceKind::Passthrough { .. } => Some("auth.passthrough"),
            SourceKind::Oidc { .. } => Some("auth.oidc"),
            SourceKind::Http { .. } => Some("auth.http"),
            SourceKind::Socket { .. } => Some("auth.socket"),
            SourceKind::Target { .. } => None,
        }
    }

    /// The source's slice of the declaration, as its component reads it:
    /// the kind's fields, plus what the resolution key leaves out (an exec,
    /// http or socket source's `timeout`, in milliseconds; an http source's
    /// `probe`).
    pub fn config(&self) -> anyhow::Result<serde_json::Value> {
        use anyhow::Context as _;
        // A component reads its own `config`, as declared.
        if let SourceKind::Component { config, .. } = &self.kind {
            return Ok(config.0.clone());
        }
        let tagged = serde_json::to_value(&self.kind).context("serialize the source")?;
        let mut inner = match tagged {
            serde_json::Value::Object(m) => m
                .into_iter()
                .next()
                .map(|(_, v)| v)
                .unwrap_or(serde_json::Value::Null),
            other => other,
        };
        let timeout = match &self.kind {
            SourceKind::Exec { timeout, .. }
            | SourceKind::Http { timeout, .. }
            | SourceKind::Socket { timeout, .. } => Some(*timeout),
            _ => None,
        };
        if let serde_json::Value::Object(m) = &mut inner {
            if let Some(timeout) = timeout {
                m.insert(
                    "timeout_ms".to_string(),
                    serde_json::Value::from(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
                );
            }
            if let SourceKind::Http { probe, .. } = &self.kind {
                m.insert(
                    "probe".to_string(),
                    serde_json::to_value(probe).context("serialize the `http` probe")?,
                );
            }
        }
        Ok(inner)
    }

    /// A target source's address, which core resolves.
    pub fn target(&self) -> Option<&str> {
        match &self.kind {
            SourceKind::Target { addr } => Some(addr),
            _ => None,
        }
    }

    /// The runner its command and sign-in run under.
    pub fn runner(&self) -> Option<&str> {
        match &self.kind {
            SourceKind::Exec { runner, .. } => runner.as_deref(),
            _ => None,
        }
    }

    /// How long its command may run before it fails as timed out, for a
    /// source that runs one: its own `timeout`, or [`EXEC_DEFAULT_TIMEOUT`].
    pub fn command_timeout(&self) -> Option<std::time::Duration> {
        match &self.kind {
            SourceKind::Exec { timeout, .. } => Some(*timeout),
            _ => None,
        }
    }

    /// The targets its command runs from (`tools`), as declared: empty for a
    /// source whose command is looked up on the host's PATH or its runner's.
    pub fn tools(&self) -> &[String] {
        match &self.kind {
            SourceKind::Exec { tools, .. } | SourceKind::Component { tools, .. } => tools,
            _ => &[],
        }
    }

    /// The sign-in argvs `heph auth login` runs for it.
    pub fn login(&self) -> &[Vec<String>] {
        match &self.kind {
            SourceKind::Exec { login, .. } | SourceKind::Passthrough { login, .. } => login,
            _ => &[],
        }
    }

    /// The variables its command and sign-in get over the allowlist, with
    /// `${workspace}` rendered.
    pub fn own_env(&self, root: &std::path::Path) -> anyhow::Result<Vec<(String, String)>> {
        match &self.kind {
            SourceKind::Exec { env, .. } if !env.is_empty() => render_exec_env(env, root),
            _ => Ok(Vec::new()),
        }
    }

    /// A digest of the host values its `pass_env` hands the command, or
    /// `None` for a source that passes none: what the host folds, keyed with
    /// the home's secret, into the resolution key (as `pass-env:<keyed>`),
    /// so a stored entry is served only under the values it was acquired
    /// with. `host` is how the command's values are read
    /// ([`SourceContext::env`]: unset and empty are one).
    ///
    /// [`SourceContext::env`]: hplugin::credential::source::SourceContext::env
    pub fn pass_env_digest(&self, host: impl Fn(&str) -> Option<String>) -> Option<String> {
        let SourceKind::Exec { pass_env, env, .. } = &self.kind else {
            return None;
        };
        if pass_env.is_empty() {
            return None;
        }
        Some(pass_env_digest(&passed_env(pass_env, env, host)))
    }

    /// Whether `name` reaches its command through `pass_env`: named there and
    /// not set by its own `env`, which wins a name. So a conflict on `name`
    /// can say which of the two put it in the command's environment.
    pub fn passes_env(&self, name: &str) -> bool {
        let SourceKind::Exec { pass_env, env, .. } = &self.kind else {
            return false;
        };
        !env.contains_key(name) && pass_env.iter().any(|n| n == name)
    }

    /// Its command's argv with `${workspace}` rendered, when that changes it:
    /// `None` for a source whose `run` is passed as written (no `tools`, or
    /// no token). See [`render_exec_run`].
    pub fn rendered_run(&self, root: &std::path::Path) -> anyhow::Result<Option<Vec<String>>> {
        match &self.kind {
            SourceKind::Exec { run, tools, .. } if !tools.is_empty() => {
                let rendered = render_exec_run(run, tools, root)?;
                Ok((rendered != *run).then_some(rendered))
            }
            _ => Ok(None),
        }
    }

    /// A one-line label for `heph auth status` / `heph auth explain`.
    pub fn label(&self) -> String {
        match &self.kind {
            SourceKind::Env { names, fields, .. } => {
                format!("env({})", env_vars(names, fields).join(","))
            }
            SourceKind::File { path, .. } => format!("file({path})"),
            SourceKind::Exec { run, tools, .. } => {
                let program = run.first().map(String::as_str).unwrap_or("");
                // Where the program comes from is part of what the source is:
                // a tool target's, or whatever this host's PATH (or the
                // runner's) resolves. Without tools the label is as it was.
                if tools.is_empty() {
                    format!("exec({program})")
                } else {
                    format!("exec({program} from {})", tools.join(","))
                }
            }
            SourceKind::Passthrough { paths, .. } => {
                let mut names: Vec<&str> = paths.keys().map(String::as_str).collect();
                names.sort_unstable();
                format!("passthrough({})", names.join(","))
            }
            SourceKind::Oidc { .. } => "oidc".to_string(),
            // No query: a label is printed by status, explain and every
            // failure, and a query is where a URL carries a key.
            SourceKind::Http { url, .. } => {
                format!(
                    "http({})",
                    url.split_once('?').map_or(url.as_str(), |(u, _)| u)
                )
            }
            SourceKind::Socket { path, .. } => format!("socket({path})"),
            SourceKind::Target { addr } => format!("target({addr})"),
            // The config is the plugin's, and may be long: the component
            // names the source, and its probe's reason says the rest.
            SourceKind::Component {
                component, tools, ..
            } => {
                if tools.is_empty() {
                    component.clone()
                } else {
                    format!("{component}(from {})", tools.join(","))
                }
            }
        }
    }

    /// What to tell a human when this source's probe fails.
    ///
    /// Every kind ships a default so a chain that applies nowhere is never a bare
    /// "no source applies": the fix is attached to the line that failed. An
    /// author who knows better overrides it with `hint`.
    ///
    /// `sign_in_repairs` is the walk's typed verdict on this source's skip
    /// (the engine's `WalkStep::sign_in_repairs`): an exec source offers its
    /// `login` only then, never for a program that is not there.
    pub fn default_hint(&self, sign_in_repairs: bool) -> String {
        match &self.kind {
            SourceKind::Env { names, fields, .. } => format!(
                "set {} in this environment, or add it to the job's secrets",
                env_vars(names, fields).join(", ")
            ),
            SourceKind::File { path, .. } => {
                format!("create {path}, or sign in with the tool that writes it")
            }
            // With `tools`, the probe skips only when a tool does not resolve,
            // and its reason names the address: the fix is the BUILD file.
            SourceKind::Exec { tools, .. } if !tools.is_empty() => format!(
                "declare the tool targets {} (and check the addresses), or remove them from `tools`",
                tools.join(", ")
            ),
            // Without `tools`, the program is looked up where it runs, on this
            // host's PATH or in its runner. A name with a `/` is a path, as
            // `execvp` reads it, and is never looked up.
            SourceKind::Exec {
                run, login, runner, ..
            } => {
                let program = run.first().map(String::as_str).unwrap_or("the command");
                let fix = match runner {
                    _ if program.contains('/') => {
                        format!("create {program}, or point `run` at an executable that exists")
                    }
                    None => format!(
                        "install {program} on this host's PATH, or give the source a `runner` \
                         that provides it"
                    ),
                    Some(r) => format!("install {program} in the runner {r}"),
                };
                if sign_in_repairs && !login.is_empty() {
                    format!("{fix}; then run `heph auth login`")
                } else {
                    fix
                }
            }
            SourceKind::Passthrough { paths, .. } => {
                let mut ps: Vec<&str> = paths.values().map(String::as_str).collect();
                ps.sort_unstable();
                format!("sign in with the tool that writes {}", ps.join(", "))
            }
            SourceKind::Oidc { .. } => format!(
                "no OIDC token is present in this environment: set {} or {}",
                super::sources::GENERIC_OIDC_TOKEN,
                super::sources::GENERIC_OIDC_TOKEN_FILE
            ),
            SourceKind::Http { .. } | SourceKind::Socket { .. } => {
                let vars = super::requests::template_vars(self);
                if vars.is_empty() {
                    let what = match &self.kind {
                        SourceKind::Socket { path, .. } => {
                            format!("start the service that listens on {path}")
                        }
                        _ => "check that the endpoint is reachable from this host".to_string(),
                    };
                    format!(
                        "{what}, or give the source a `when` that selects the hosts where it \
                         applies"
                    )
                } else {
                    format!(
                        "set {} in this environment, or give the source a `when` that selects \
                         the hosts where it applies",
                        vars.into_iter().collect::<Vec<_>>().join(", ")
                    )
                }
            }
            SourceKind::Target { .. } => {
                "this source is selected by `when`, and no `when` matched here".to_string()
            }
            // A component signs in itself, or its tools are missing.
            SourceKind::Component { .. } if sign_in_repairs => "run `heph auth login`".to_string(),
            SourceKind::Component { tools, .. } if !tools.is_empty() => format!(
                "declare the tool targets {} (and check the addresses), or remove them from \
                 `tools`",
                tools.join(", ")
            ),
            SourceKind::Component { component, .. } => {
                format!("see why `{component}` does not apply here, above")
            }
        }
    }

    /// Parse one chain entry.
    ///
    /// A bare string is an address; a dict is an inline source. There is no `ref`
    /// kind to learn, because an address already is one.
    pub fn parse(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::String(_) | Value::Template(_) => Ok(Self {
                kind: SourceKind::Target {
                    addr: string(v, "sources")?,
                },
                when: None,
                credentials: vec![],
                present: None,
                hint: None,
            }),
            Value::Map(m) => Self::parse_inline(m),
            other => anyhow::bail!(
                "a credential source must be a target address or a dict (normally written with a \
                 `heph.auth.*` constructor), got {other:?}"
            ),
        }
    }

    fn parse_inline(m: &std::collections::HashMap<String, Value>) -> anyhow::Result<Self> {
        // Every field below is read through `string`/`strings`/`str_map`, which
        // refuse a deferred reference — nothing here is a template, so the text
        // would reach a subprocess, an OIDC endpoint or a file path verbatim. The
        // one place a reference belongs is a `present` template, which
        // `Presentation::parse` handles.
        let kind_name = m
            .get("kind")
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "an inline credential source needs a `kind` — one of env, file, exec, \
                     passthrough, oidc, http, socket. Normally you write `heph.auth.exec([...])` rather than \
                     the dict"
                )
            })
            .and_then(|v| string(v, "kind"))?;

        // Shared fields, taken off first so the per-kind match sees only its own.
        let when = m.get("when").map(|v| string(v, "when")).transpose()?;
        let when = when.as_deref().map(When::parse).transpose()?;
        let credentials = m
            .get("credentials")
            .map(|v| strings(v, "credentials"))
            .transpose()?
            .unwrap_or_default();
        let present = m.get("present").map(Presentation::parse).transpose()?;
        let hint = m.get("hint").map(|v| string(v, "hint")).transpose()?;

        let fields = m
            .get("fields")
            .map(|v| field_map(v, "fields"))
            .transpose()?
            .unwrap_or_default();
        // A path for every text source; `http` alone may name a JWT (R-D11),
        // so each other kind takes the path back out with `path_only`.
        let expires = m.get("expires").map(Expires::parse).transpose()?;
        let login = m
            .get("login")
            .map(parse_login)
            .transpose()?
            .unwrap_or_default();
        // `kind` names the source kind in the dict, so the material kind a
        // source declares (D4) travels as `yields`; the constructors take it
        // as `kind`.
        let yields = m.get("yields").map(parse_material_kind).transpose()?;
        let ttl = m.get("ttl").map(parse_source_ttl).transpose()?;

        if let Some(component) = component_kind(&kind_name)? {
            const SHARED: &[&str] = &["kind", "when", "credentials", "present", "hint"];
            if let Some(extra) = m
                .keys()
                .filter(|k| !SHARED.contains(&k.as_str()) && *k != "config" && *k != "tools")
                .min()
            {
                anyhow::bail!(
                    "credential source `{component}`: unknown field `{extra}` (a component \
                     source takes `config` and `tools` beside the shared fields)"
                );
            }
            let config = match m.get("config") {
                None => serde_json::Value::Object(serde_json::Map::new()),
                Some(v @ Value::Map(_)) => component_config(v, "config")?,
                Some(other) => anyhow::bail!(
                    "credential source `{component}`: `config` must be a dict, got {}",
                    other.render()
                ),
            };
            let tools = m
                .get("tools")
                .map(|v| strings(v, "tools"))
                .transpose()?
                .unwrap_or_default();
            return Ok(Self {
                kind: SourceKind::Component {
                    component: component.to_owned(),
                    config: CanonicalJson(config),
                    tools,
                },
                when,
                credentials,
                present,
                hint,
            });
        }

        let Some(inline_kind) = InlineKind::parse(&kind_name) else {
            anyhow::bail!(
                "unknown credential source kind {kind_name:?} — core knows env, file, exec, \
                 passthrough, oidc, http and socket, and nothing else. There is deliberately no per-product \
                 source: a secret manager is `exec` with a field map, or a target when its tool \
                 lives in an environment"
            );
        };
        let kind = match inline_kind {
            InlineKind::Env => {
                let names = m.get("names").map(|v| strings(v, "names")).transpose()?;
                let fields = match (names.is_some(), m.contains_key("fields")) {
                    (true, true) => anyhow::bail!(
                        "an `env` credential source names its variables either as a list \
                         (each lands in its own name, lowercased) or as `fields` (material \
                         field → variable), not both"
                    ),
                    (false, false) => anyhow::bail!(
                        "an `env` credential source needs `names`, or `fields` mapping each \
                         material field to a variable"
                    ),
                    (true, false) => BTreeMap::new(),
                    (false, true) => env_field_map(&fields)?,
                };
                let names = names.unwrap_or_default();
                if names.is_empty() && fields.is_empty() {
                    anyhow::bail!("an `env` credential source needs at least one name");
                }
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "names",
                        "fields",
                        "yields",
                    ],
                    "env",
                )?;
                SourceKind::Env {
                    names,
                    fields,
                    yields,
                }
            }
            InlineKind::File => {
                let path = string(
                    m.get("path").ok_or_else(|| {
                        anyhow::anyhow!("a `file` credential source needs a `path`")
                    })?,
                    "path",
                )?;
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "path",
                        "fields",
                        "expires",
                        "yields",
                        "ttl",
                    ],
                    "file",
                )?;
                let expires = Expires::path_only(expires, "file")?;
                SourceKind::File {
                    path,
                    fields,
                    expires,
                    yields,
                    ttl,
                }
            }
            InlineKind::Exec => {
                let run = strings(
                    m.get("run").ok_or_else(|| {
                        anyhow::anyhow!("an `exec` credential source needs `run`")
                    })?,
                    "run",
                )?;
                if run.is_empty() {
                    anyhow::bail!("an `exec` credential source needs a non-empty `run` argv");
                }
                let runner = m.get("runner").map(|v| string(v, "runner")).transpose()?;
                let tools = m
                    .get("tools")
                    .map(|v| strings(v, "tools"))
                    .transpose()?
                    .unwrap_or_default();
                validate_exec_tools(&tools, runner.as_deref().filter(|r| *r != "local"))?;
                validate_exec_run(&run, &tools)?;
                let env = m
                    .get("env")
                    .map(|v| str_map(v, "env"))
                    .transpose()?
                    .unwrap_or_default();
                validate_exec_env(&env)?;
                let pass_env = m
                    .get("pass_env")
                    .map(|v| strings(v, "pass_env"))
                    .transpose()?
                    .map(validate_pass_env)
                    .transpose()?
                    .unwrap_or_default();
                let timeout = match m.get("timeout") {
                    None => EXEC_DEFAULT_TIMEOUT,
                    Some(v) => {
                        use anyhow::Context as _;
                        let t = string(v, "timeout")?;
                        let d = hcore::units::parse_duration(&t)
                            .context("an `exec` source's `timeout`")?;
                        if d.is_zero() {
                            anyhow::bail!(
                                "an `exec` source's `timeout` must be longer than zero; leave it \
                                 out for the default ({})",
                                hcore::units::format_duration(EXEC_DEFAULT_TIMEOUT)
                            );
                        }
                        d
                    }
                };
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "run",
                        "fields",
                        "expires",
                        "login",
                        "runner",
                        "tools",
                        "env",
                        "pass_env",
                        "timeout",
                        "yields",
                        "ttl",
                    ],
                    "exec",
                )?;
                let expires = Expires::path_only(expires, "exec")?;
                SourceKind::Exec {
                    run,
                    fields,
                    expires,
                    login,
                    // `"local"` is the spelling for "this host" everywhere else
                    // in heph (the exec driver's `runner`), so it means the same
                    // here rather than naming a target called `local`.
                    runner: runner.filter(|r| r != "local"),
                    tools,
                    env,
                    pass_env,
                    timeout,
                    yields,
                    ttl,
                }
            }
            InlineKind::Passthrough => {
                let paths = m
                    .get("paths")
                    .map(|v| str_map(v, "paths"))
                    .transpose()?
                    .unwrap_or_default();
                if paths.is_empty() {
                    anyhow::bail!(
                        "a `passthrough` credential source needs `paths` — heph exposes the host \
                         files you name, and takes no view about which product wrote them"
                    );
                }
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "paths",
                        "login",
                    ],
                    "passthrough",
                )?;
                SourceKind::Passthrough { paths, login }
            }
            InlineKind::Oidc => {
                // An `oidc` source reads the token the environment carries; it
                // selects nothing. A provider a plugin registers is that
                // plugin's function, which `heph.auth.oidc` calls; a
                // hand-written dict cannot, so one naming any provider is
                // pointed at the function (G8, D7).
                if let Some(v) = m.get("provider") {
                    let named = match v {
                        Value::String(p) if !p.is_empty() => format!(" (here {p:?})"),
                        _ => String::new(),
                    };
                    anyhow::bail!(
                        "an inline `oidc` source takes no `provider`{named}: it reads the token \
                         from {token}, else the file {token_file} names. An identity-token \
                         provider is a function call: `heph.auth.oidc(\"<plugin>.<name>\")` for \
                         a plugin's, `heph.auth.oidc(\"{generic}\")` for the token named by \
                         variable or file",
                        token = super::sources::GENERIC_OIDC_TOKEN,
                        token_file = super::sources::GENERIC_OIDC_TOKEN_FILE,
                        generic = super::functions::generic_oidc_reference(),
                    );
                }
                let audience = m
                    .get("audience")
                    .map(|v| string(v, "audience"))
                    .transpose()?
                    .unwrap_or_default();
                reject(
                    m,
                    &["kind", "when", "credentials", "present", "hint", "audience"],
                    "oidc",
                )?;
                SourceKind::Oidc { audience }
            }
            InlineKind::Http => {
                let url = string(
                    m.get("url").ok_or_else(|| {
                        anyhow::anyhow!("an `http` credential source needs a `url`")
                    })?,
                    "url",
                )?;
                let headers = m
                    .get("headers")
                    .map(|v| str_map(v, "headers"))
                    .transpose()?
                    .unwrap_or_default();
                let probe = match m.get("probe").map(|v| string(v, "probe")).transpose()? {
                    None => HttpProbe::None,
                    Some(p) if p == "connect" => HttpProbe::Connect,
                    Some(p) => anyhow::bail!(
                        "an `http` source's `probe` is `connect` or left out, not {p:?}: \
                         left out, the probe makes no request"
                    ),
                };
                let timeout = parse_request_timeout(m, "http")?;
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "url",
                        "headers",
                        "fields",
                        "expires",
                        "probe",
                        "timeout",
                        "yields",
                        "ttl",
                    ],
                    "http",
                )?;
                super::requests::check_http(&url, &headers)?;
                SourceKind::Http {
                    url,
                    headers,
                    fields,
                    expires,
                    probe,
                    timeout,
                    yields,
                    ttl,
                }
            }
            InlineKind::Socket => {
                let path = string(
                    m.get("path").ok_or_else(|| {
                        anyhow::anyhow!("a `socket` credential source needs a `path`")
                    })?,
                    "path",
                )?;
                let request = match m.get("request") {
                    None => SocketRequest {
                        method: "GET".to_string(),
                        path: "/".to_string(),
                        headers: BTreeMap::new(),
                        body: None,
                    },
                    Some(v) => parse_socket_request(v)?,
                };
                let timeout = parse_request_timeout(m, "socket")?;
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "path",
                        "request",
                        "fields",
                        "expires",
                        "timeout",
                        "yields",
                        "ttl",
                    ],
                    "socket",
                )?;
                super::requests::check_socket(&path, &request)?;
                let expires = Expires::path_only(expires, "socket")?;
                SourceKind::Socket {
                    path,
                    request,
                    fields,
                    expires,
                    timeout,
                    yields,
                    ttl,
                }
            }
        };

        Ok(Self {
            kind,
            when,
            credentials,
            present,
            hint,
        })
    }
}

/// The one template token an `exec` source's `env` values understand.
pub const WORKSPACE_TOKEN: &str = "workspace";

/// Check an `exec` source's `tools` on the declaration, where its author sees it.
///
/// Each entry must parse as a dependency address (`//pkg:name`, `:name`,
/// optionally `|output`); the package it is relative to is the credential's,
/// which the engine supplies when it resolves it. `tools` with a `runner` is
/// refused: the runner owns the command's `PATH`, so the tools would not be
/// where the command looks.
fn validate_exec_tools(tools: &[String], runner: Option<&str>) -> anyhow::Result<()> {
    if tools.is_empty() {
        return Ok(());
    }
    if let Some(runner) = runner {
        anyhow::bail!(
            "an `exec` credential source may not set both `tools` and `runner` ({runner}): the \
             runner owns the command's PATH, so the tools would not be on it. Drop one"
        );
    }
    for tool in tools {
        hplugin::driver::TargetAddr::parse(tool, &hmodel::htpkg::PkgBuf::from("")).map_err(
            |e| anyhow::anyhow!("an `exec` source's tool {tool:?} is not an address: {e:#}"),
        )?;
    }
    Ok(())
}

/// Check an `exec` source's `env` on the declaration, where its author sees it.
///
/// `PATH` is refused because the probe answers "does `run[0]` resolve" against
/// the host's (or the runner's) `PATH`: a source that replaced it would run a
/// program other than the one the probe found, and the chain would have chosen
/// it for the wrong reason. A tool from elsewhere is a `runner`'s job.
///
/// A value is a template with exactly one token, `${workspace}`, plus `$$` for
/// a literal `$`. Anything else is refused rather than passed through, so a
/// shell-ism like `${HOME}` fails here instead of reaching the vendor CLI as
/// literal text.
fn validate_exec_env(env: &BTreeMap<String, String>) -> anyhow::Result<()> {
    for (name, value) in env {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            anyhow::bail!("an `exec` source's `env` has an invalid variable name {name:?}");
        }
        if name == "PATH" {
            anyhow::bail!(
                "an `exec` source may not set `PATH` in its `env`: the probe looks `run[0]` up \
                 on the host's `PATH` (or the runner's), so a source that replaced it would run \
                 a different program from the one the probe found. Declare the program's target \
                 in `tools`, or put it in a `runner`"
            );
        }
        check_workspace_template(value, &format!("`env` value for `{name}`"))?;
    }
    Ok(())
}

/// An `env` source's `fields`: material field → host variable. A literal is
/// refused: a fixed value is not read from the environment, and an `env`
/// source with one is an `exec` or `file` source's job.
fn env_field_map(fields: &FieldMap) -> anyhow::Result<BTreeMap<String, String>> {
    if fields.is_empty() {
        anyhow::bail!("an `env` credential source's `fields` must name at least one variable");
    }
    fields
        .iter()
        .map(|(field, r)| match r {
            FieldRef::Path(var) if !var.is_empty() && !var.contains(['=', '\0']) => {
                Ok((field.clone(), var.clone()))
            }
            FieldRef::Path(var) => anyhow::bail!(
                "an `env` credential source's field `{field}` names {var:?}, which is not a \
                 variable name"
            ),
            FieldRef::Literal { .. } => anyhow::bail!(
                "an `env` credential source's field `{field}` is a literal: its `fields` name \
                 host variables"
            ),
        })
        .collect()
}

/// Check an `exec` source with `tools`'s `run` arguments on the declaration.
///
/// Its command runs in its kept sandbox, not in the workspace, so a
/// workspace file is named `${workspace}/…` (or by an absolute path). The
/// arguments after `run[0]` are templates as `env` values are; `run[0]` is
/// the tools' file name and stays literal. A source without tools runs in
/// the workspace root and its `run` is passed as written, as it always was.
fn validate_exec_run(run: &[String], tools: &[String]) -> anyhow::Result<()> {
    if tools.is_empty() {
        return Ok(());
    }
    for (i, arg) in run.iter().enumerate().skip(1) {
        check_workspace_template(arg, &format!("`run` argument {i}"))?;
    }
    Ok(())
}

/// `value` is a template whose one token is `${workspace}`, with `$$` for a
/// literal `$`, and no NUL byte. `what` names the value: "`env` value for
/// `X`".
fn check_workspace_template(value: &str, what: &str) -> anyhow::Result<()> {
    if value.contains('\0') {
        anyhow::bail!("an `exec` source's {what} contains a NUL byte");
    }
    for piece in hcore::template::parse(value)
        .map_err(|e| anyhow::anyhow!("{e:#}"))
        .map_err(|e| anyhow::anyhow!("an `exec` source's {what}: {e}"))?
    {
        if let hcore::template::Piece::Ref(r) = piece
            && !(r.kind.is_none() && r.arg == WORKSPACE_TOKEN)
        {
            anyhow::bail!(
                "`{}` in the `exec` source's {what}: the only token there is \
                 `${{{WORKSPACE_TOKEN}}}` (the workspace root). Write a literal `$` as `$$`",
                r.raw
            );
        }
    }
    Ok(())
}

/// An `exec` source's `env` with `${workspace}` resolved to `root`, ready to
/// set on its command, its `login` and its in-sandbox refresh — all three run
/// against the same workspace, so all three see the same values.
pub fn render_exec_env(
    env: &BTreeMap<String, String>,
    root: &std::path::Path,
) -> anyhow::Result<Vec<(String, String)>> {
    env.iter()
        .map(|(name, value)| {
            let rendered = render_workspace(value, root, || format!("`env` value for `{name}`"))?;
            Ok((name.clone(), rendered))
        })
        .collect()
}

/// Each `pass_env` name the source's own `env` does not set, with its host
/// value (`None` when unset): what the command is handed, in `pass_env`'s
/// (sorted) order. A name `env` sets is `env`'s, and its host value reaches
/// neither the command nor the key.
pub(crate) fn passed_env(
    pass_env: &[String],
    env: &BTreeMap<String, String>,
    host: impl Fn(&str) -> Option<String>,
) -> Vec<(String, Option<String>)> {
    pass_env
        .iter()
        .filter(|n| !env.contains_key(n.as_str()))
        .map(|n| (n.clone(), host(n)))
        .collect()
}

/// A digest of [`passed_env`]: each name, then its value or the mark of an
/// unset one, each part length-prefixed so no two lists share one.
fn pass_env_digest(passed: &[(String, Option<String>)]) -> String {
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut put = |b: &[u8]| {
        h.update(&u64::try_from(b.len()).unwrap_or(u64::MAX).to_le_bytes());
        h.update(b);
    };
    for (name, value) in passed {
        put(name.as_bytes());
        match value {
            Some(v) => {
                put(b"=");
                put(v.as_bytes());
            }
            None => put(b"unset"),
        }
    }
    format!("{:032x}", h.digest128())
}

/// An `exec` source's `run` as its command gets it: with `tools`, every
/// argument after `run[0]` has `${workspace}` resolved to `root` (the
/// command runs in its kept sandbox, so a relative path names nothing in the
/// workspace); without, `run` as written.
pub fn render_exec_run(
    run: &[String],
    tools: &[String],
    root: &std::path::Path,
) -> anyhow::Result<Vec<String>> {
    if tools.is_empty() {
        return Ok(run.to_vec());
    }
    run.iter()
        .enumerate()
        .map(|(i, arg)| {
            if i == 0 {
                Ok(arg.clone())
            } else {
                render_workspace(arg, root, || format!("`run` argument {i}"))
            }
        })
        .collect()
}

/// Resolve `${workspace}` in `value` to `root`. `what` names the value for an
/// error.
fn render_workspace(
    value: &str,
    root: &std::path::Path,
    what: impl Fn() -> String,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    hcore::template::render(value, |r| {
        if r.kind.is_none() && r.arg == WORKSPACE_TOKEN {
            root.to_str().map(str::to_string).ok_or_else(|| {
                anyhow::anyhow!(
                    "the workspace root {} is not UTF-8, so `${{{WORKSPACE_TOKEN}}}` cannot be \
                     written into the {}",
                    root.display(),
                    what()
                )
            })
        } else {
            anyhow::bail!("`{}` is not a token here", r.raw)
        }
    })
    .with_context(|| format!("the `exec` source's {}", what()))
}

/// `login` is a list of argvs, but one argv is by far the common case, so a
/// single flat list of strings is accepted and read as one command.
fn parse_login(v: &Value) -> anyhow::Result<Vec<Vec<String>>> {
    match v {
        Value::List(items) => {
            if items
                .iter()
                .all(|i| matches!(i, Value::String(_) | Value::Template(_)))
            {
                let argv = strings(v, "login")?;
                return Ok(if argv.is_empty() { vec![] } else { vec![argv] });
            }
            items.iter().map(|i| strings(i, "login")).collect()
        }
        other => anyhow::bail!(
            "credential `login` must be an argv or a list of argvs, got {other:?} — a list, \
             because some tools keep more than one login store"
        ),
    }
}

/// Reject a key that means nothing for this kind.
///
/// A silently-ignored `login` on an `oidc` source is a workflow the author
/// believes exists and does not, which surfaces much later as an expiry nobody
/// can repair.
/// An `http` or `socket` source's `timeout`, [`REQUEST_DEFAULT_TIMEOUT`]
/// when unset.
fn parse_request_timeout(
    m: &std::collections::HashMap<String, Value>,
    kind: &str,
) -> anyhow::Result<Duration> {
    use anyhow::Context as _;
    let Some(v) = m.get("timeout") else {
        return Ok(REQUEST_DEFAULT_TIMEOUT);
    };
    let d = hcore::units::parse_duration(&string(v, "timeout")?)
        .with_context(|| format!("a `{kind}` source's `timeout`"))?;
    if d.is_zero() {
        anyhow::bail!(
            "a `{kind}` source's `timeout` must be longer than zero; leave it out for the \
             default ({})",
            hcore::units::format_duration(REQUEST_DEFAULT_TIMEOUT)
        );
    }
    Ok(d)
}

/// A `socket` source's `request`: a path (`"/token"`), or a dict of
/// `method`, `path`, `headers` and `body`.
fn parse_socket_request(v: &Value) -> anyhow::Result<SocketRequest> {
    let m = match v {
        Value::String(_) | Value::Template(_) => {
            return Ok(SocketRequest {
                method: "GET".to_string(),
                path: string(v, "request")?,
                headers: BTreeMap::new(),
                body: None,
            });
        }
        Value::Map(m) => m,
        _ => anyhow::bail!(
            "a `socket` source's `request` is a path or a dict of method, path, headers and body"
        ),
    };
    let mut unknown: Vec<&str> = m
        .keys()
        .map(String::as_str)
        .filter(|k| !["method", "path", "headers", "body"].contains(k))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        anyhow::bail!(
            "a `socket` source's `request` does not take {}: it accepts `method`, `path`, \
             `headers` and `body`",
            unknown.join(", ")
        );
    }
    let opt = |k: &str| m.get(k).map(|v| string(v, k)).transpose();
    Ok(SocketRequest {
        method: opt("method")?.unwrap_or_else(|| "GET".to_string()),
        path: opt("path")?.unwrap_or_else(|| "/".to_string()),
        headers: m
            .get("headers")
            .map(|v| str_map(v, "headers"))
            .transpose()?
            .unwrap_or_default(),
        body: opt("body")?,
    })
}

fn reject(
    m: &std::collections::HashMap<String, Value>,
    allowed: &[&str],
    kind: &str,
) -> anyhow::Result<()> {
    let mut unknown: Vec<&str> = m
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    anyhow::bail!(
        "a `{kind}` credential source does not take {} — it accepts {}",
        unknown
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", "),
        allowed
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }
    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }
    fn list(vs: &[&str]) -> Value {
        Value::List(vs.iter().map(|v| s(v)).collect())
    }

    #[test]
    fn a_bare_address_is_a_source_with_no_syntax_of_its_own() {
        let d = SourceDecl::parse(&s("//auth:secrets")).expect("parse");
        assert!(matches!(d.kind, SourceKind::Target { .. }));
    }

    #[test]
    fn an_exec_source_carries_its_argv_and_field_map() {
        let d = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            (
                "run",
                list(&["secrets", "read", "-format=json", "secret/cf"]),
            ),
            ("fields", map(&[("token", s("data.token"))])),
            ("expires", s("expires_in")),
            ("credentials", s("//auth:secrets")),
        ]))
        .expect("parse");
        let SourceKind::Exec { run, fields, .. } = &d.kind else {
            panic!("expected exec")
        };
        assert_eq!(run.first().map(String::as_str), Some("secrets"));
        assert_eq!(
            fields.get("token"),
            Some(&FieldRef::Path("data.token".to_string()))
        );
        assert_eq!(d.credentials, vec!["//auth:secrets".to_string()]);
    }

    fn exec_with_env(env: Value) -> anyhow::Result<SourceDecl> {
        SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["cloud", "configure", "export-credentials"])),
            ("env", env),
        ]))
    }

    /// `timeout` on an exec source: 5m when unset, parsed as a duration, refused
    /// when zero or not a duration — and never part of the resolution key, so
    /// setting it keeps the source's cached material.
    #[test]
    fn an_exec_source_timeout_defaults_and_reaches_no_key() {
        let exec = |timeout: Option<&str>| {
            let mut m = vec![("kind", s("exec")), ("run", list(&["cloud"]))];
            if let Some(t) = timeout {
                m.push(("timeout", s(t)));
            }
            SourceDecl::parse(&map(&m))
        };
        let timeout_of = |d: &SourceDecl| match &d.kind {
            SourceKind::Exec { timeout, .. } => *timeout,
            other => panic!("not exec: {other:?}"),
        };
        let default = exec(None).expect("default");
        assert_eq!(timeout_of(&default), EXEC_DEFAULT_TIMEOUT);
        let short = exec(Some("1s")).expect("1s");
        assert_eq!(timeout_of(&short), std::time::Duration::from_secs(1));
        assert_eq!(
            serde_json::to_string(&default).expect("default"),
            serde_json::to_string(&short).expect("short"),
        );
        for bad in ["0s", "soon"] {
            let err = exec(Some(bad)).expect_err(bad);
            assert!(format!("{err:#}").contains("timeout"), "{bad}: {err:#}");
        }
    }

    /// `env` on an exec source: `${workspace}` is the only token, `$$` the only
    /// escape, and `PATH` is the probe's to answer.
    #[test]
    fn an_exec_source_env_takes_the_workspace_token_and_nothing_else() {
        let d = exec_with_env(map(&[
            ("CLOUD_CONFIG_FILE", s("${workspace}/tools/cloud/config")),
            ("PRICE", s("$$5")),
        ]))
        .expect("parse");
        let SourceKind::Exec { env, .. } = &d.kind else {
            panic!("expected exec")
        };
        let rendered =
            render_exec_env(env, std::path::Path::new("/repo")).expect("render the workspace");
        assert_eq!(
            rendered,
            [
                (
                    "CLOUD_CONFIG_FILE".to_string(),
                    "/repo/tools/cloud/config".to_string()
                ),
                ("PRICE".to_string(), "$5".to_string()),
            ]
        );

        let cases: [(&str, Value, &str); 6] = [
            (
                "PATH",
                map(&[("PATH", s("/opt/bin"))]),
                "may not set `PATH`",
            ),
            (
                "a shell-ism",
                map(&[("X", s("${HOME}/x"))]),
                "the only token there is",
            ),
            (
                "a near-miss token",
                map(&[("X", s("${workspaces}/x"))]),
                "the only token there is",
            ),
            (
                "a kinded token",
                map(&[("X", s("${file:workspace}"))]),
                "the only token there is",
            ),
            (
                "a deferred value",
                map(&[("X", s("${read://infra:cfg}"))]),
                "deferred",
            ),
            ("a bad name", map(&[("A=B", s("x"))]), "invalid variable"),
        ];
        for (what, env, want) in cases {
            let err = exec_with_env(env).expect_err(what);
            assert!(format!("{err:#}").contains(want), "{what}: {err:#}");
        }
    }

    fn exec_with_run(run: &[&str], tools: &[&str]) -> anyhow::Result<SourceDecl> {
        let mut m = vec![("kind", s("exec")), ("run", list(run))];
        if !tools.is_empty() {
            m.push(("tools", list(tools)));
        }
        SourceDecl::parse(&map(&m))
    }

    /// B2: a tools source runs in its kept sandbox, so its `run` arguments
    /// after `run[0]` take `${workspace}` (and `$$`) as `env` values do, and
    /// nothing else; `run[0]` stays the tools' literal file name. A source
    /// without tools passes `run` as written, `$` included.
    #[test]
    fn a_tools_sources_run_takes_the_workspace_token() {
        let root = std::path::Path::new("/repo");
        let d = exec_with_run(&["cli", "--config=${workspace}/c.ini", "$$5"], &["//t:cli"])
            .expect("parse");
        assert_eq!(
            d.rendered_run(root).expect("render"),
            Some(vec![
                "cli".to_string(),
                "--config=/repo/c.ini".to_string(),
                "$5".to_string()
            ])
        );
        // Nothing to render: no rendered run, so the key is the declaration.
        let plain = exec_with_run(&["cli", "get"], &["//t:cli"]).expect("parse");
        assert_eq!(plain.rendered_run(root).expect("render"), None);
        // Without tools, `run` is the host's command line, untouched.
        let host = exec_with_run(&["cloud", "${HOME}", "$x"], &[]).expect("parse");
        assert_eq!(host.rendered_run(root).expect("render"), None);
        assert_eq!(
            render_exec_run(&["cloud".into(), "${HOME}".into()], &[], root).expect("render"),
            ["cloud", "${HOME}"]
        );

        for (what, run, want) in [
            ("a shell-ism", ["cli", "${HOME}/x"], "`run` argument 1"),
            ("a near-miss", ["cli", "${workspaces}"], "the only token"),
            ("a NUL", ["cli", "a\0b"], "NUL"),
        ] {
            let err = exec_with_run(&run, &["//t:cli"]).expect_err(what);
            assert!(format!("{err:#}").contains(want), "{what}: {err:#}");
        }
    }

    /// A declaration using none of the new fields serializes as it did before
    /// them: the serialization is the credential store's resolution key, so a
    /// new key would make every existing cached credential unreachable after
    /// an upgrade, and re-acquire it.
    #[test]
    fn an_unchanged_declaration_keeps_its_resolution_key() {
        let d = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["cloud"])),
            ("present", map(&[("helper", s("cloud"))])),
        ]))
        .expect("parse");
        assert_eq!(
            serde_json::to_string(&d).expect("serialize"),
            r#"{"kind":{"Exec":{"run":["cloud"],"fields":{},"expires":null,"login":[],"runner":null}},"when":null,"credentials":[],"present":{"env":{},"files":{},"helper":{"presenter":"cloud"}},"hint":null}"#
        );
    }

    /// R-D11: an `http` source's `expires` path keeps the bare-string key it
    /// always had; the JWT form is a dict in the key, so a source that
    /// switches between the two never shares material.
    #[test]
    fn an_http_expires_path_keeps_its_key_and_jwt_exp_is_a_dict() {
        let http = |expires: Value| {
            let d = SourceDecl::parse(&map(&[
                ("kind", s("http")),
                ("url", s("http://127.0.0.1:1/t")),
                ("fields", map(&[("token", s("value"))])),
                ("expires", expires),
            ]))
            .expect("parse");
            serde_json::to_string(&d.kind).expect("serialize")
        };
        assert_eq!(
            http(s("expires_in")),
            r#"{"Http":{"url":"http://127.0.0.1:1/t","fields":{"token":"value"},"expires":"expires_in"}}"#
        );
        assert_eq!(
            http(map(&[("jwt_exp", s("value"))])),
            r#"{"Http":{"url":"http://127.0.0.1:1/t","fields":{"token":"value"},"expires":{"jwt_exp":"value"}}}"#
        );
        for (bad, says) in [
            (
                map(&[("jwt", s("value"))]),
                "got a dict with keys [\"jwt\"]",
            ),
            (
                map(&[("jwt_exp", s("value")), ("x", s("y"))]),
                "got a dict with keys [\"jwt_exp\", \"x\"]",
            ),
            (map(&[("jwt_exp", s(""))]), "names an empty JSON path"),
        ] {
            let err = SourceDecl::parse(&map(&[
                ("kind", s("http")),
                ("url", s("http://127.0.0.1:1/t")),
                ("fields", map(&[("token", s("value"))])),
                ("expires", bad),
            ]))
            .expect_err(says);
            assert!(format!("{err:#}").contains(says), "{err:#}");
        }
    }

    /// D8: a declared `kind` and a source `ttl` reach the resolution key
    /// (`yields`, and the ttl in whole seconds), each only when set: the
    /// declaration above, with neither, keeps its bytes.
    #[test]
    fn a_declared_kind_and_ttl_reach_the_key_only_when_set() {
        let d = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["ci", "auth", "token"])),
            ("yields", s("bearer")),
            ("ttl", s("45m")),
        ]))
        .expect("parse");
        assert_eq!(
            serde_json::to_string(&d.kind).expect("serialize"),
            r#"{"Exec":{"run":["ci","auth","token"],"fields":{},"expires":null,"login":[],"runner":null,"yields":"bearer","ttl":2700}}"#
        );
        let e = SourceDecl::parse(&map(&[
            ("kind", s("env")),
            ("names", list(&["CI_TOKEN"])),
            ("yields", s("bearer")),
        ]))
        .expect("parse");
        assert_eq!(
            serde_json::to_string(&e.kind).expect("serialize"),
            r#"{"Env":{"names":["CI_TOKEN"],"yields":"bearer"}}"#
        );
    }

    fn parse_err(pairs: &[(&str, Value)]) -> String {
        format!("{:#}", SourceDecl::parse(&map(pairs)).expect_err("refused"))
    }

    /// D4, I14: a declared kind is checked by name when the declaration is
    /// parsed. A raw text fills the kind's one field nothing else supplies;
    /// a JSON field map must name each field the kind holds; a field of
    /// another kind, `files`, and an unknown kind are refused.
    #[test]
    fn a_declared_kind_checks_by_name_not_structure() {
        let raw = FieldMap::new();
        let lit = |f: &str| {
            FieldMap::from([(
                f.to_string(),
                FieldRef::Literal {
                    literal: "x".to_string(),
                },
            )])
        };
        let path = |fs: &[&str]| -> FieldMap {
            fs.iter()
                .map(|f| ((*f).to_string(), FieldRef::Path((*f).to_string())))
                .collect()
        };
        let kinds = test_kinds();
        let k = |name: &str| Declared::find(Some(name), &kinds).expect("known");
        let (keypair, basic, bearer, id_token) = ("keypair", "basic", "bearer", "id_token");
        // Accepted, and where a raw text lands.
        for (kind, fields, is_raw, want) in [
            (bearer, raw.clone(), true, Some("token")),
            (id_token, raw.clone(), true, Some("id_token")),
            (basic, lit("username"), true, Some("password")),
            (basic, lit("password"), true, Some("username")),
            (bearer, path(&["token"]), false, None),
            (keypair, path(&["key_id", "secret_key"]), false, None),
            (
                keypair,
                path(&["key_id", "secret_key", "session_token"]),
                false,
                None,
            ),
            // A field no kind owns rides along.
            (bearer, lit("registry"), true, Some("token")),
        ] {
            assert_eq!(
                text_raw_field(k(kind), &fields, is_raw).expect("accepted"),
                want,
                "{kind} {fields:?}"
            );
        }
        // Refused, each naming what is wrong.
        for (kind, fields, is_raw, wants) in [
            (basic, raw.clone(), true, "needs username, password"),
            (keypair, raw.clone(), true, "key_id, secret_key"),
            (bearer, lit("token"), true, "nothing would read its output"),
            (
                bearer,
                path(&["id_token"]),
                false,
                "`id_token` is id_token's",
            ),
            (bearer, lit("password"), true, "`password` is basic's"),
            (keypair, path(&["key_id"]), false, "names no secret_key"),
            // By name: the PascalCase spellings an undeclared source may use
            // are not the kind's fields.
            (
                keypair,
                path(&["KeyId", "SecretKey"]),
                false,
                "names no key_id",
            ),
            (
                hplugin::credential::source::FILES_KIND,
                raw.clone(),
                true,
                "a source that reads text yields fields",
            ),
        ] {
            let err = format!(
                "{:#}",
                text_raw_field(k(kind), &fields, is_raw).expect_err("refused")
            );
            assert!(err.contains(wants), "{kind} {fields:?}: {err}");
        }

        // Through the source, with the registered kinds handed beside its
        // config: an unknown kind, `files`, and a mismatch. The parser
        // takes any name; which kinds exist is the registry's.
        let exec = |yields: &str, fields: Option<Value>| {
            let mut pairs = vec![
                ("kind", s("exec")),
                ("run", list(&["sh"])),
                ("yields", s(yields)),
            ];
            if let Some(f) = fields {
                pairs.push(("fields", f));
            }
            let config = SourceDecl::parse(&map(&pairs))
                .expect("parse")
                .config()
                .expect("config");
            let source = super::super::sources::sources()
                .into_iter()
                .find(|s| s.name() == "exec")
                .expect("exec");
            let yields = hcore::blocking::block_on(source.yields(&config, &kinds));
            format!("{:#}", yields.expect_err("refused"))
        };
        let unknown = exec("Bearer", None);
        assert!(
            unknown.contains("unknown material kind \"Bearer\""),
            "case-sensitive"
        );
        // A kind of an unconfigured plugin's: the remedy is its entry.
        assert!(
            unknown.contains("`plugins:`") && unknown.contains("`heph tool plugin list`"),
            "{unknown}"
        );
        assert!(exec("files", None).contains("yields fields"));
        assert!(
            exec("keypair", Some(map(&[("token", s("t"))]))).contains("`token` is bearer's"),
            "a JSON field of another kind"
        );
        // A kind on a source that reads no text is not a key it takes.
        assert!(
            parse_err(&[
                ("kind", s("passthrough")),
                ("paths", map(&[("c", s("~/.cloud"))])),
                ("yields", s("bearer")),
            ])
            .contains("does not take `yields`")
        );
    }

    /// D4: an env source with a declared kind puts one variable in the
    /// kind's field; variables that already are the kind's fields stay as
    /// they are; anything else is refused when the kinds are checked.
    #[test]
    fn a_declared_env_kind_maps_one_variable() {
        let kinds = test_kinds();
        let k = |name: &str| Declared::find(Some(name), &kinds).expect("known");
        let names = |ns: &[&str]| ns.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
        assert_eq!(
            env_fields(&names(&["CI_TOKEN"]), k("bearer")).expect("one"),
            ["token"]
        );
        assert_eq!(
            env_fields(
                &names(&["KEY_ID", "SECRET_KEY", "SESSION_TOKEN"]),
                k("keypair")
            )
            .expect("the kind's own names"),
            ["key_id", "secret_key", "session_token"]
        );
        for (ns, kind, wants) in [
            // By name: `cloud_key_id` is not the kind's field.
            (
                &["CLOUD_KEY_ID", "CLOUD_SECRET_KEY"][..],
                "keypair",
                "names no key_id, secret_key",
            ),
            (&["A", "B"][..], "bearer", "names no token"),
            (&["PASS"][..], "basic", "needs username, password"),
            (&["ID_TOKEN"][..], "bearer", "`id_token` is id_token's"),
        ] {
            let err = format!(
                "{:#}",
                env_fields(&names(ns), k(kind)).expect_err("refused")
            );
            assert!(err.contains(wants), "{ns:?} {kind}: {err}");
        }
    }

    /// `fields` lands each variable in the field it is mapped to, and with a
    /// declared kind must name every field the kind requires: the error
    /// names the one it misses.
    #[test]
    fn env_field_pairs_map_variables_and_name_a_missing_required_field() {
        let kinds = test_kinds();
        let basic = || Declared::find(Some("basic"), &kinds).expect("known");
        let fields = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(f, v)| ((*f).to_string(), (*v).to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        let both = fields(&[("username", "CI_LOGIN"), ("password", "CI_SECRET")]);
        assert_eq!(
            env_field_pairs(&[], &both, basic()).expect("covers basic"),
            [
                ("CI_SECRET".to_string(), "password".to_string()),
                ("CI_LOGIN".to_string(), "username".to_string()),
            ]
        );
        let err = format!(
            "{:#}",
            env_field_pairs(&[], &fields(&[("username", "CI_LOGIN")]), basic())
                .expect_err("no password")
        );
        assert!(err.contains("names no password"), "{err}");
        // Undeclared, any field goes.
        assert_eq!(
            env_field_pairs(&[], &fields(&[("anything", "X")]), None).expect("undeclared"),
            [("X".to_string(), "anything".to_string())]
        );
    }

    /// An `env` source takes its variables as `names` or as `fields`: both,
    /// or neither, is refused; a literal or an empty variable in `fields` is
    /// not a variable.
    #[test]
    fn an_env_source_takes_names_or_fields_never_both() {
        let env = |extra: &[(&str, Value)]| {
            let mut m = vec![("kind", s("env"))];
            m.extend(extra.iter().cloned());
            SourceDecl::parse(&map(&m))
        };
        let fields = map(&[("username", s("CI_LOGIN"))]);
        let err = format!(
            "{:#}",
            env(&[("names", list(&["A"])), ("fields", fields.clone())]).expect_err("both")
        );
        assert!(err.contains("not both"), "{err}");
        let err = format!("{:#}", env(&[]).expect_err("neither"));
        assert!(err.contains("needs `names`, or `fields`"), "{err}");

        let d = env(&[("fields", fields)]).expect("fields alone");
        let SourceKind::Env { names, fields, .. } = &d.kind else {
            panic!("expected env")
        };
        assert!(names.is_empty());
        assert_eq!(fields.get("username").map(String::as_str), Some("CI_LOGIN"));

        for (bad, wants) in [
            (map(&[("username", s(""))]), "not a variable name"),
            (map(&[("username", s("A=B"))]), "not a variable name"),
            (
                map(&[("username", map(&[(LITERAL_KEY, s("me"))]))]),
                "is a literal",
            ),
            (map(&[]), "at least one variable"),
        ] {
            let err = format!("{:#}", env(&[("fields", bad)]).expect_err("refused"));
            assert!(err.contains(wants), "{err}");
        }
    }

    fn exec_passing(pass_env: &[&str]) -> anyhow::Result<SourceDecl> {
        SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["cloud"])),
            ("pass_env", list(pass_env)),
        ]))
    }

    /// `pass_env` takes exact variable names, sorted; a pattern, an empty
    /// name, a duplicate and `PATH` are refused.
    #[test]
    fn pass_env_takes_sorted_exact_names() {
        let d = exec_passing(&["TOOL_CONFIG_DIR", "CLOUD_PROFILE", "_X1"]).expect("names");
        let SourceKind::Exec { pass_env, .. } = &d.kind else {
            panic!("expected exec")
        };
        assert_eq!(pass_env, &["CLOUD_PROFILE", "TOOL_CONFIG_DIR", "_X1"]);

        for (names, wants) in [
            (&["CLOUD_*"][..], "not a variable name"),
            (&["1ABC"][..], "not a variable name"),
            (&[""][..], "not a variable name"),
            (&["A-B"][..], "not a variable name"),
            (
                &["CLOUD_PROFILE", "CLOUD_PROFILE"][..],
                "`CLOUD_PROFILE` twice",
            ),
            (&["PATH"][..], "may not pass `PATH`"),
        ] {
            let err = format!("{:#}", exec_passing(names).expect_err("refused"));
            assert!(err.contains(wants), "{names:?}: {err}");
        }
    }

    /// `pass_env_digest`: `None` without `pass_env`; set and unset differ, as
    /// two values do; a name the source's `env` sets is `env`'s, so its host
    /// value moves nothing.
    #[test]
    fn pass_env_digest_holds_set_and_unset_values_env_does_not_override() {
        let host = |pairs: &'static [(&'static str, &'static str)]| {
            move |n: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        assert_eq!(
            exec_passing(&[])
                .expect("parse")
                .pass_env_digest(host(&[("CLOUD_PROFILE", "a")])),
            None
        );
        let d = exec_passing(&["CLOUD_PROFILE"]).expect("parse");
        let a = d.pass_env_digest(host(&[("CLOUD_PROFILE", "a")]));
        let b = d.pass_env_digest(host(&[("CLOUD_PROFILE", "b")]));
        let unset = d.pass_env_digest(host(&[]));
        assert!(a.is_some() && unset.is_some());
        assert_ne!(a, b);
        assert_ne!(a, unset);
        assert_eq!(
            a,
            d.pass_env_digest(host(&[("CLOUD_PROFILE", "a"), ("OTHER", "x")]))
        );

        let overridden = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["cloud"])),
            ("pass_env", list(&["CLOUD_PROFILE", "TOOL_CONFIG_DIR"])),
            ("env", map(&[("CLOUD_PROFILE", s("fixed"))])),
        ]))
        .expect("parse");
        assert_eq!(
            overridden.pass_env_digest(host(&[("CLOUD_PROFILE", "a")])),
            overridden.pass_env_digest(host(&[("CLOUD_PROFILE", "b")])),
            "`env` wins CLOUD_PROFILE: its host value is not passed"
        );
        assert!(!overridden.passes_env("CLOUD_PROFILE"));
        assert!(overridden.passes_env("TOOL_CONFIG_DIR"));
        assert!(!overridden.passes_env("OTHER"));
    }

    /// An empty `pass_env` keeps the key a source without it always had.
    #[test]
    fn an_empty_pass_env_keeps_the_resolution_key() {
        let plain = SourceDecl::parse(&map(&[("kind", s("exec")), ("run", list(&["cloud"]))]))
            .expect("parse");
        let empty = exec_passing(&[]).expect("parse");
        assert_eq!(
            serde_json::to_string(&plain).expect("ser"),
            serde_json::to_string(&empty).expect("ser")
        );
    }

    /// D4: a source with no declared kind is typed from its fields as
    /// before: a raw text is `value`, a JSON map its keys, an env variable
    /// its name lowercased — none of them refused for being no kind.
    #[test]
    fn an_undeclared_source_is_still_typed_from_its_fields() {
        assert_eq!(
            text_raw_field(None, &FieldMap::new(), true).expect("raw"),
            Some(RAW_FIELD)
        );
        let fields = FieldMap::from([("tokén".to_string(), FieldRef::Path("t".to_string()))]);
        assert_eq!(text_raw_field(None, &fields, false).expect("json"), None);
        assert_eq!(
            env_fields(&["ID_TOKEN".to_string(), "X".to_string()], None).expect("env"),
            ["id_token", "x"]
        );
    }

    /// A source's `ttl` is a duration of at least a second, on `exec` and
    /// `file` only; it parses into whole seconds.
    #[test]
    fn a_source_ttl_parses_on_exec_and_file() {
        for kind in ["exec", "file"] {
            let mut pairs = vec![
                ("kind", s(kind)),
                ("run", list(&["sh"])),
                ("path", s("~/t")),
            ];
            pairs.retain(|(k, _)| !matches!((kind, *k), ("exec", "path") | ("file", "run")));
            pairs.push(("ttl", s("1h")));
            let d = SourceDecl::parse(&map(&pairs)).expect("parse");
            let ttl = match d.kind {
                SourceKind::Exec { ttl, .. } | SourceKind::File { ttl, .. } => ttl,
                other => panic!("{other:?}"),
            };
            assert_eq!(ttl, Some(Duration::from_secs(3600)), "{kind}");
        }
        let exec_ttl =
            |t: &str| parse_err(&[("kind", s("exec")), ("run", list(&["sh"])), ("ttl", s(t))]);
        assert!(exec_ttl("0s").contains("at least 1s"));
        assert!(exec_ttl("soon").contains("a source's `ttl`"));
        assert!(
            parse_err(&[
                ("kind", s("env")),
                ("names", list(&["T"])),
                ("ttl", s("1h"))
            ])
            .contains("does not take `ttl`")
        );
    }

    /// `tools` parses as a list of addresses (`|output` allowed), labels the
    /// source by where its program comes from, and is refused with a `runner`
    /// (which owns PATH) or when an entry is not an address.
    #[test]
    fn an_exec_source_parses_its_tools() {
        let exec = |extra: Vec<(&str, Value)>| {
            let mut m = vec![("kind", s("exec")), ("run", list(&["cloud"]))];
            m.extend(extra);
            SourceDecl::parse(&map(&m))
        };
        let d = exec(vec![("tools", list(&["//tools:cloud", ":ci|bin"]))]).expect("parse");
        let SourceKind::Exec { tools, .. } = &d.kind else {
            panic!("expected exec")
        };
        assert_eq!(tools, &["//tools:cloud".to_string(), ":ci|bin".to_string()]);
        assert_eq!(d.label(), "exec(cloud from //tools:cloud,:ci|bin)");
        assert_eq!(
            exec(vec![]).expect("no tools").label(),
            "exec(cloud)",
            "E1: a source without tools labels as before"
        );
        // `runner = "local"` is this host, not a runner: no conflict.
        exec(vec![
            ("tools", list(&["//tools:cloud"])),
            ("runner", s("local")),
        ])
        .expect("local runner");

        let err = exec(vec![
            ("tools", list(&["//tools:cloud"])),
            ("runner", s("//tools:devenv")),
        ])
        .expect_err("tools with a runner");
        assert!(
            format!("{err:#}").contains("both `tools` and `runner`"),
            "{err:#}"
        );
        let err = exec(vec![("tools", list(&["//a:b|c|d"]))]).expect_err("bad address");
        assert!(format!("{err:#}").contains("is not an address"), "{err:#}");
    }

    /// Two exec sources differing only in `env` are two declarations, so they
    /// key two different stores of material.
    #[test]
    fn an_exec_source_env_is_part_of_the_declaration() {
        let a = exec_with_env(map(&[("CLOUD_CONFIG_FILE", s("${workspace}/a"))])).expect("a");
        let b = exec_with_env(map(&[("CLOUD_CONFIG_FILE", s("${workspace}/b"))])).expect("b");
        assert_ne!(
            serde_json::to_string(&a).expect("a"),
            serde_json::to_string(&b).expect("b")
        );
    }

    #[test]
    fn login_accepts_one_argv_and_a_list_of_them() {
        let one = parse_login(&list(&["cloud", "auth", "login"])).expect("parse");
        assert_eq!(one.len(), 1);
        let two = parse_login(&Value::List(vec![
            list(&["cloud", "auth", "login"]),
            list(&["cloud", "auth", "application-default", "login"]),
        ]))
        .expect("parse");
        assert_eq!(two.len(), 2);
    }

    #[test]
    fn there_is_no_produces_on_an_inline_exec_source() {
        // A command that writes files is a target, so naming files here has to
        // fail loudly rather than be quietly ignored.
        let err = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["x"])),
            ("produces", map(&[("cred", s("c.json"))])),
        ]))
        .expect_err("must fail");
        assert!(format!("{err:#}").contains("`produces`"), "{err:#}");
    }

    /// The failure the whole mechanism exists to remove, and the one place it
    /// could still have shipped: a driver that opts in wholesale and then
    /// substitutes in only some of its fields.
    ///
    /// Whether heph split it already or not, and in the fields matched on by
    /// hand too.
    #[test]
    fn a_reference_in_a_hand_parsed_source_field_is_refused() {
        let text = "${read://infra:role}";
        let split = Value::Template(Box::new(
            hcore::references::Template::of(text).expect("splits"),
        ));
        for v in [s(text), split] {
            let refused = |what: &str, r: anyhow::Result<()>| {
                let err = format!("{:#}", r.expect_err(what));
                assert!(err.contains("does not accept one"), "{what}: {err}");
            };
            refused("an address", SourceDecl::parse(&v).map(drop));
            refused(
                "a path",
                field_map(&map(&[("f", v.clone())]), "fields").map(drop),
            );
            let literal = map(&[(LITERAL_KEY, v.clone())]);
            refused(
                "a literal",
                field_map(&map(&[("f", literal)]), "fields").map(drop),
            );
            refused(
                "a login",
                parse_login(&Value::List(vec![v.clone()])).map(drop),
            );
            refused("a request", parse_socket_request(&v).map(drop));
        }
    }

    #[test]
    fn a_deferred_reference_in_a_source_field_is_refused_rather_than_passed_through() {
        // An argv element that would reach the subprocess verbatim.
        let err = SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            (
                "run",
                list(&[
                    "cloud",
                    "auth",
                    "assume-role",
                    "--role",
                    "${read://infra:role}",
                ]),
            ),
        ]))
        .expect_err("must refuse");
        assert!(
            format!("{err:#}").contains("does not accept one"),
            "{err:#}"
        );

        // A handle that would reach the OIDC endpoint verbatim.
        SourceDecl::parse(&map(&[
            ("kind", s("oidc")),
            ("audience", s("${read://infra:wif}")),
        ]))
        .expect_err("an audience selects the token, so it is hashed and cannot be deferred");

        // And the standing rule that a runner spec is never deferrable.
        SourceDecl::parse(&map(&[
            ("kind", s("exec")),
            ("run", list(&["secrets"])),
            ("runner", s("${read://infra:runner}")),
        ]))
        .expect_err("a runner's fingerprint moves every consumer's key, so it is never deferred");
    }

    /// `InlineKind::ALL` is the schema's list and the only way into the parser's
    /// match. Every listed kind must reach its own arm (failing, if at all, on a
    /// missing field), and a near-miss must not.
    #[test]
    fn every_listed_inline_kind_is_one_the_parser_knows() {
        let unknown = "unknown credential source kind";
        for kind in InlineKind::ALL.map(InlineKind::name) {
            if let Err(err) = SourceDecl::parse(&map(&[("kind", s(kind))])) {
                assert!(
                    !format!("{err:#}").contains(unknown),
                    "schema lists {kind:?}, parser refuses it: {err:#}"
                );
            }
        }
        for near_miss in ["Env", "envs", "target", ""] {
            let err = SourceDecl::parse(&map(&[("kind", s(near_miss))]))
                .expect_err("a near-miss kind must fail");
            assert!(
                format!("{err:#}").contains(unknown),
                "{near_miss:?}: {err:#}"
            );
        }
    }

    /// An `oidc` source reads the token from `HEPH_OIDC_TOKEN`, else the
    /// file `HEPH_OIDC_TOKEN_FILE` names: there is nothing to select, so its
    /// dict, its label and its config carry no provider.
    #[test]
    fn an_oidc_source_has_no_provider() {
        for pairs in [
            vec![("kind", s("oidc"))],
            vec![("kind", s("oidc")), ("audience", s("a"))],
        ] {
            let decl = SourceDecl::parse(&map(&pairs)).unwrap_or_else(|e| panic!("{e:#}"));
            assert_eq!(decl.label(), "oidc");
            let config = decl.config().expect("config");
            assert!(config.get("provider").is_none(), "{config}");
        }
    }

    /// D7: an inline `oidc` dict cannot reach the plugin that declares a
    /// provider, and the auth plugin's own needs no name, so a dict naming
    /// any `provider` (the old `generic` included) is refused at parse,
    /// pointing at the function for both.
    #[test]
    fn an_inline_oidc_with_a_plugin_provider_points_at_the_function() {
        for (provider, quoted) in [
            (s("fixture_ci"), Some("\"fixture_ci\"")),
            (s("generic"), Some("\"generic\"")),
            (s("detect"), Some("\"detect\"")),
            // An empty or non-string value is refused without quoting it.
            (s(""), None),
            (Value::Bool(true), None),
        ] {
            for extra in [vec![], vec![("audience", s("a"))]] {
                let mut pairs = vec![("kind", s("oidc")), ("provider", provider.clone())];
                pairs.extend(extra);
                let msg = parse_err(&pairs);
                for want in [
                    "an inline `oidc` source takes no `provider`",
                    "heph.auth.oidc(\"<plugin>.<name>\")",
                    "heph.auth.oidc(\"auth.generic\")",
                ]
                .into_iter()
                .chain(quoted)
                {
                    assert!(msg.contains(want), "{want:?} missing from: {msg}");
                }
                assert!(!msg.contains("\"\""), "an empty name quoted: {msg}");
            }
        }
    }

    /// An `http` URL that starts with a host variable is the whole endpoint
    /// from the host (a CI provider's token request URL): its scheme is checked
    /// once expanded. A literal start must still be http or https, and a
    /// `$$` is a literal `$`, not a variable.
    #[test]
    fn an_http_url_may_start_with_a_host_variable() {
        let http = |url: &str| SourceDecl::parse(&map(&[("kind", s("http")), ("url", s(url))]));
        for ok in [
            "$CI_TOKEN_REQUEST_URL&audience=a",
            "$URL",
            "https://example.test/$PATH",
            "http://127.0.0.1:1/t",
        ] {
            http(ok).unwrap_or_else(|e| panic!("{ok:?} must parse: {e:#}"));
        }
        for bad in [
            "ftp://example.test/",
            "$$URL",
            "example.test/$URL",
            "",
            "${URL}",
        ] {
            http(bad).expect_err(bad);
        }
    }

    /// A dotted kind is a component; its config is keyed with every map's
    /// keys sorted, whatever order the dict arrived in.
    #[test]
    fn component_source_parses_and_keys() {
        let nested = |pairs: &[(&str, Value)]| map(pairs);
        let a = SourceDecl::parse(&map(&[
            ("kind", s("vendor.thing")),
            (
                "config",
                nested(&[
                    ("zeta", s("z")),
                    (
                        "alpha",
                        nested(&[("y", Value::Int(2)), ("b", Value::Bool(true))]),
                    ),
                    (
                        "list",
                        Value::List(vec![nested(&[("k2", s("2")), ("k1", s("1"))])]),
                    ),
                ]),
            ),
            ("tools", list(&["//tools:cli"])),
            ("hint", s("sign in")),
        ]))
        .expect("parses");
        assert_eq!(a.component(), Some("vendor.thing"));
        assert_eq!(a.tools(), ["//tools:cli".to_owned()]);
        assert!(a.login().is_empty());
        assert_eq!(a.label(), "vendor.thing(from //tools:cli)");
        // The component reads its own config, not the tagged declaration.
        assert_eq!(a.config().unwrap()["zeta"], "z");
        let key = serde_json::to_string(&a).unwrap();
        assert!(
            key.contains(
                r#"{"Component":{"component":"vendor.thing","config":{"alpha":{"b":true,"y":2},"list":[{"k1":"1","k2":"2"}],"zeta":"z"},"tools":["//tools:cli"]}}"#
            ),
            "{key}"
        );
        // A `preserve_order` map in reverse insertion order keys the same.
        let mut reversed = serde_json::Map::new();
        reversed.insert("zeta".into(), serde_json::json!("z"));
        reversed.insert("alpha".into(), serde_json::json!({"y": 2, "b": true}));
        reversed.insert("list".into(), serde_json::json!([{"k2": "2", "k1": "1"}]));
        assert_eq!(
            serde_json::to_string(&CanonicalJson(serde_json::Value::Object(reversed))).unwrap(),
            r#"{"alpha":{"b":true,"y":2},"list":[{"k1":"1","k2":"2"}],"zeta":"z"}"#
        );
        // No config is an empty one; tools left out of the key when none.
        let bare = SourceDecl::parse(&map(&[("kind", s("vendor.thing"))])).expect("parses");
        assert_eq!(bare.config().unwrap(), serde_json::json!({}));
        assert!(!serde_json::to_string(&bare).unwrap().contains("tools"));
        // A malformed dotted kind, a field of another kind, a non-dict config
        // and a deferred reference in the config are refused.
        for (bad, why) in [
            (map(&[("kind", s("Vendor.thing"))]), "<plugin>.<name>"),
            (map(&[("kind", s("vendor."))]), "<plugin>.<name>"),
            (map(&[("kind", s("a.b.c"))]), "<plugin>.<name>"),
            (
                map(&[("kind", s("vendor.thing")), ("run", list(&["x"]))]),
                "unknown field `run`",
            ),
            (
                map(&[("kind", s("vendor.thing")), ("config", s("x"))]),
                "must be a dict",
            ),
            (
                map(&[
                    ("kind", s("vendor.thing")),
                    ("config", nested(&[("k", s("${read://:x}"))])),
                ]),
                "config.k",
            ),
        ] {
            let err = SourceDecl::parse(&bad).expect_err("refused");
            assert!(format!("{err:#}").contains(why), "{why}: {err:#}");
        }
    }

    #[test]
    fn a_product_named_source_kind_is_refused_with_the_reason() {
        let err = SourceDecl::parse(&map(&[("kind", s("fixture_vendor"))])).expect_err("must fail");
        assert!(format!("{err:#}").contains("field map"), "{err:#}");
    }

    #[test]
    fn the_when_vocabulary_is_closed() {
        assert_eq!(When::parse("ci").expect("parse"), When::Ci);
        assert_eq!(
            When::parse("ci:fixture_ci").expect("parse"),
            When::CiProvider("fixture_ci".to_string())
        );
        assert_eq!(
            When::parse("env:CI_JOB").expect("parse"),
            When::Env("CI_JOB".to_string())
        );
        assert_eq!(
            When::parse("os:darwin").expect("parse"),
            When::Os("darwin".to_string())
        );
        // Not an expression language.
        drop(When::parse("ci && !os:darwin").expect_err("not an expression language"));
        drop(When::parse("os:windows").expect_err("not a supported target"));
    }

    /// The fixture detectors a plugin would register: one matching any
    /// non-empty value, one matching only `true`.
    fn detectors() -> Vec<CiDetector> {
        vec![
            CiDetector::new("any_ci", "ANY_CI_MARK"),
            CiDetector::new("fixture_ci", "FIXTURE_CI").value("true"),
        ]
    }

    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        |n: &str| {
            vars.iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_string())
        }
    }

    /// G8: `when = "ci"` is the conventional `CI` (set, non-empty, not
    /// `false` in any case) or any registered detector.
    #[test]
    fn plain_ci_follows_the_conventional_variable_or_any_detector() {
        let d = detectors();
        let unmet = |vars| When::Ci.unmet(&env_of(vars), &d);
        assert!(unmet(&[]).is_some());
        assert!(unmet(&[("CI", "true")]).is_none());
        assert!(unmet(&[("CI", "1")]).is_none());
        assert!(unmet(&[("CI", "")]).is_some());
        assert!(unmet(&[("CI", "false")]).is_some());
        assert!(unmet(&[("CI", "FALSE")]).is_some());
        // A detector stands in for `CI`.
        assert!(unmet(&[("ANY_CI_MARK", "x")]).is_none());
        assert!(unmet(&[("FIXTURE_CI", "TRUE")]).is_none());
        assert!(unmet(&[("FIXTURE_CI", "1")]).is_some());
        // No detector registered: only `CI`.
        assert!(
            When::Ci
                .unmet(&env_of(&[("ANY_CI_MARK", "x")]), &[])
                .is_some()
        );
    }

    /// G8: `ci:<name>` holds when that detector matches, never on `CI`
    /// alone; a name no plugin registered is refused at parse and skipped
    /// with the same text at probe.
    #[test]
    fn a_named_ci_asks_its_registered_detector() {
        let d = detectors();
        let named = When::CiProvider("fixture_ci".to_string());
        assert!(
            named
                .unmet(&env_of(&[("FIXTURE_CI", "true")]), &d)
                .is_none()
        );
        let reason = named
            .unmet(&env_of(&[("FIXTURE_CI", "false")]), &d)
            .expect("unmet");
        assert!(reason.contains("FIXTURE_CI"), "{reason}");
        assert!(named.unmet(&env_of(&[("CI", "true")]), &d).is_some());
        // The other detector does not answer for this one.
        assert!(named.unmet(&env_of(&[("ANY_CI_MARK", "x")]), &d).is_some());
        check_when(&named, &d).expect("registered");

        let unknown = When::CiProvider("nope_ci".to_string());
        let err = format!("{:#}", check_when(&unknown, &d).expect_err("unregistered"));
        assert!(
            err.contains("no registered CI detector `nope_ci`")
                && err.contains("any_ci, fixture_ci"),
            "{err}"
        );
        let err = format!(
            "{:#}",
            check_when(&unknown, &[]).expect_err("none registered")
        );
        assert!(err.contains("(registered: none)"), "{err}");
        let reason = unknown
            .unmet(&env_of(&[("CI", "true")]), &d)
            .expect("unmet");
        assert!(
            reason.contains("no registered CI detector `nope_ci`"),
            "{reason}"
        );
        // Every other `when` passes the parse-time check.
        check_when(&When::Ci, &[]).expect("plain ci");
        check_when(&When::Env("X".to_string()), &[]).expect("env");
    }

    #[test]
    fn every_kind_ships_a_hint() {
        let kinds = [
            SourceKind::Env {
                names: vec!["A".to_string()],
                fields: BTreeMap::new(),
                yields: None,
            },
            SourceKind::File {
                path: "~/x".to_string(),
                fields: BTreeMap::new(),
                expires: None,
                yields: None,
                ttl: None,
            },
            SourceKind::Exec {
                run: vec!["cloud".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: None,
                tools: vec![],
                env: BTreeMap::new(),
                pass_env: vec![],
                timeout: EXEC_DEFAULT_TIMEOUT,
                yields: None,
                ttl: None,
            },
            SourceKind::Passthrough {
                paths: BTreeMap::from([("c".to_string(), "~/.cloud".to_string())]),
                login: vec![],
            },
            SourceKind::Oidc {
                audience: "a".to_string(),
            },
            SourceKind::Target {
                addr: "//a:b".to_string(),
            },
        ];
        for kind in kinds {
            let d = SourceDecl {
                kind,
                when: None,
                credentials: vec![],
                present: None,
                hint: None,
            };
            assert!(
                !d.default_hint(false).is_empty(),
                "{} has no hint",
                d.label()
            );
        }
    }

    /// An exec source has no `tools`, so its hint never says to add one: it
    /// names where the program is looked up (this host's PATH, or its runner),
    /// and a path is created, not installed.
    #[test]
    fn an_exec_hint_names_where_the_program_is_looked_up() {
        let exec = |program: &str, runner: Option<&str>| SourceDecl {
            kind: SourceKind::Exec {
                run: vec![program.to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: runner.map(str::to_string),
                tools: vec![],
                env: BTreeMap::new(),
                pass_env: vec![],
                timeout: EXEC_DEFAULT_TIMEOUT,
                yields: None,
                ttl: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        };
        let host = exec("secrets", None).default_hint(false);
        assert_eq!(
            host,
            "install secrets on this host's PATH, or give the source a `runner` that provides it"
        );
        assert_eq!(
            exec("secrets", Some("//tools:devenv")).default_hint(false),
            "install secrets in the runner //tools:devenv"
        );
        assert_eq!(
            exec("/opt/bin/secrets", None).default_hint(false),
            "create /opt/bin/secrets, or point `run` at an executable that exists"
        );
        for h in [&host, &exec("secrets", Some("//t:r")).default_hint(false)] {
            assert!(!h.contains("tools"), "{h}");
        }
    }

    /// An exec source with a `login` offers it only when the walk says a
    /// sign-in repairs its skip (typed), never for a missing program.
    #[test]
    fn an_exec_hint_offers_the_sign_in_only_when_it_repairs() {
        let d = SourceDecl {
            kind: SourceKind::Exec {
                run: vec!["secrets".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![vec!["secrets".to_string(), "login".to_string()]],
                runner: None,
                tools: vec![],
                env: BTreeMap::new(),
                pass_env: vec![],
                timeout: EXEC_DEFAULT_TIMEOUT,
                yields: None,
                ttl: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        };
        assert!(!d.default_hint(false).contains("heph auth login"));
        assert!(
            d.default_hint(true)
                .ends_with("; then run `heph auth login`")
        );
    }

    #[test]
    fn an_inline_source_needs_a_kind() {
        let err = SourceDecl::parse(&Value::Map(HashMap::new())).expect_err("must fail");
        assert!(format!("{err:#}").contains("needs a `kind`"), "{err:#}");
    }

    fn http(url: &str, extra: &[(&str, Value)]) -> anyhow::Result<SourceDecl> {
        let mut pairs = vec![("kind", s("http")), ("url", s(url))];
        pairs.extend(extra.iter().cloned());
        SourceDecl::parse(&map(&pairs))
    }

    /// `$NAME` is a host variable and `$$` a literal `$`, in the URL and in
    /// a header value; any other `$`, `${…}` included, is refused when the
    /// declaration is parsed, never at acquire.
    #[test]
    fn a_request_template_takes_dollar_name_and_dollar_dollar_only() {
        let vars = |url: &str, header: &str| {
            let d = http(url, &[("headers", map(&[("X-A", s(header))]))])
                .unwrap_or_else(|e| panic!("{url} {header}: {e:#}"));
            super::super::requests::template_vars(&d)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(vars("https://h/t?k=$KEY", "Bearer $TOK"), ["KEY", "TOK"]);
        assert_eq!(vars("https://h/$$x", "a$$b"), Vec::<String>::new());
        assert_eq!(vars("https://h/$_A1.b", "$A$B"), ["A", "B", "_A1"]);
        // `$$NAME` is a literal `$` and the text `NAME`, not a variable.
        assert_eq!(vars("https://h/$$KEY", "x"), Vec::<String>::new());
        for bad in ["${KEY}", "$", "$1", "$-", "a $ b", "$é"] {
            for (url, header) in [
                (format!("https://h/{bad}"), "x".to_string()),
                ("https://h/".to_string(), bad.to_string()),
            ] {
                let err = http(&url, &[("headers", map(&[("X-A", s(&header))]))])
                    .expect_err(&format!("{url} {header}"));
                assert!(format!("{err:#}").contains("`$$`"), "{bad:?}: {err:#}");
            }
        }
        // The URL is http or https; a header name is a header name. A URL
        // that starts with a `$NAME` is checked once expanded, at acquire
        // (`an_http_url_may_start_with_a_host_variable`).
        for url in ["ftp://h/t", "h/t"] {
            http(url, &[]).expect_err(url);
        }
        http("https://h/", &[("headers", map(&[("bad name", s("v"))]))])
            .expect_err("a space in a header name");
    }

    #[test]
    fn an_http_probe_is_connect_or_left_out() {
        let probe = |v: Option<&str>| {
            let extra: Vec<(&str, Value)> = v.map(|p| ("probe", s(p))).into_iter().collect();
            http("https://h/", &extra).map(|d| match d.kind {
                SourceKind::Http { probe, .. } => probe,
                _ => panic!("expected http"),
            })
        };
        assert_eq!(probe(None).expect("default"), HttpProbe::None);
        assert_eq!(probe(Some("connect")).expect("connect"), HttpProbe::Connect);
        for bad in ["tcp", "Connect", "", "none"] {
            let err = probe(Some(bad)).expect_err(bad);
            assert!(format!("{err:#}").contains("`connect`"), "{bad}: {err:#}");
        }
        // And reaches the component's config, not the key.
        let d = http("https://h/", &[("probe", s("connect"))]).expect("parse");
        assert_eq!(d.config().expect("config")["probe"], "connect");
    }

    #[test]
    fn a_request_timeout_defaults_and_refuses_zero() {
        for kind in ["http", "socket"] {
            let base = |t: Option<&str>| {
                let mut pairs = vec![("kind", s(kind))];
                pairs.push(if kind == "http" {
                    ("url", s("https://h/"))
                } else {
                    ("path", s("/run/s.sock"))
                });
                if let Some(t) = t {
                    pairs.push(("timeout", s(t)));
                }
                SourceDecl::parse(&map(&pairs))
            };
            let timeout_ms = |d: SourceDecl| d.config().expect("config")["timeout_ms"].clone();
            assert_eq!(timeout_ms(base(None).expect("default")), 30_000);
            assert_eq!(timeout_ms(base(Some("5s")).expect("5s")), 5_000);
            for bad in ["0s", "soon"] {
                base(Some(bad)).expect_err(bad);
            }
        }
    }

    fn socket(request: Option<Value>) -> anyhow::Result<SourceDecl> {
        let mut pairs = vec![("kind", s("socket")), ("path", s("/run/s.sock"))];
        pairs.extend(request.map(|r| ("request", r)));
        SourceDecl::parse(&map(&pairs))
    }

    fn request_of(d: &SourceDecl) -> &SocketRequest {
        match &d.kind {
            SourceKind::Socket { request, .. } => request,
            _ => panic!("expected socket"),
        }
    }

    /// A socket request is a path (a GET), or a dict: GET or POST, a body
    /// only on a POST, a path from `/`, nothing else.
    #[test]
    fn a_socket_request_is_a_path_or_a_get_or_post() {
        let d = socket(None).expect("default");
        assert_eq!(
            (request_of(&d).method.as_str(), request_of(&d).path.as_str()),
            ("GET", "/")
        );
        let d = socket(Some(s("/v1/token"))).expect("a path");
        assert_eq!(
            (request_of(&d).method.as_str(), request_of(&d).path.as_str()),
            ("GET", "/v1/token")
        );
        let d = socket(Some(map(&[
            ("method", s("POST")),
            ("path", s("/t/$ID")),
            ("headers", map(&[("X-A", s("$TOK"))])),
            ("body", s(r#"{"a":"$$x $B"}"#)),
        ])))
        .expect("a full request");
        assert_eq!(request_of(&d).body.as_deref(), Some(r#"{"a":"$$x $B"}"#));
        assert_eq!(
            super::super::requests::template_vars(&d)
                .into_iter()
                .collect::<Vec<_>>(),
            ["B", "ID", "TOK"]
        );
        for (what, request, wants) in [
            (
                "a body on a GET",
                map(&[("body", s("{}"))]),
                "so its `method` is POST",
            ),
            ("PUT", map(&[("method", s("PUT"))]), "GET or POST"),
            (
                "lowercase post",
                map(&[("method", s("post"))]),
                "GET or POST",
            ),
            ("a relative path", s("token"), "starts with `/`"),
            (
                "an unknown key",
                map(&[("query", s("x"))]),
                "does not take query",
            ),
            (
                "`${…}` in the body",
                map(&[("method", s("POST")), ("body", s("${A}"))]),
                "`$$`",
            ),
            ("a list", Value::List(vec![]), "a path or a dict"),
        ] {
            let err = socket(Some(request)).expect_err(what);
            assert!(format!("{err:#}").contains(wants), "{what}: {err:#}");
        }
        // `$NAME` in the socket file's path is not a template.
        let d = SourceDecl::parse(&map(&[("kind", s("socket")), ("path", s("/run/$X.sock"))]))
            .expect("a literal path");
        assert!(super::super::requests::template_vars(&d).is_empty());
    }
}
