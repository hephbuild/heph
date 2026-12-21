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
use hplugin::credential::source::{FieldMap, FieldRef};
use std::collections::BTreeMap;

/// The key `heph.auth.literal(v)` returns its value under, and the one a
/// literal serializes under in the resolution key (D21).
pub const LITERAL_KEY: &str = "literal";

/// A `fields` map: each value a JSON path (a string) or a literal
/// (`heph.auth.literal(v)`, the dict `{"literal": v}`).
fn field_map(v: &Value, what: &str) -> anyhow::Result<FieldMap> {
    let Value::Map(m) = v else {
        anyhow::bail!("credential `{what}` must be a dict of field name → JSON path");
    };
    m.iter()
        .map(|(field, v)| {
            let r = match v {
                Value::String(path) => FieldRef::Path(path.clone()),
                Value::Map(lit) if lit.len() == 1 => match lit.get(LITERAL_KEY) {
                    Some(Value::String(literal)) => FieldRef::Literal {
                        literal: literal.clone(),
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
    /// Any CI provider heph can detect.
    Ci,
    /// One named CI provider (`ci:github_actions`).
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
                    "unknown `when` value {other:?} — the vocabulary is `ci`, `ci:<provider>`, \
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
                "unknown `when` value {s:?} — the vocabulary is `ci`, `ci:<provider>`, \
                 `interactive`, `env:NAME`, `os:linux`, `os:darwin`"
            ),
        })
    }

    /// `Some(reason)` when this `when` does not hold here, reading the host
    /// environment through `env` (empty is unset).
    pub fn unmet(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        match self {
            When::Ci => (detected_ci_provider(env).is_none())
                .then(|| "not running in a CI provider heph recognizes".to_string()),
            When::CiProvider(p) => {
                let got = detected_ci_provider(env);
                (got != Some(p.as_str())).then(|| match got {
                    Some(other) => format!("running in {other}, not {p}"),
                    None => format!("not running in {p}"),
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

/// Which CI provider a `when` names, and how heph recognizes it.
///
/// Detection is by the provider's own marker variable, never by a generic `CI`
/// alone: `CI=true` is set by a dozen things including a developer's shell
/// profile, and picking a source on it would be exactly the kind of accidental
/// identity selection the chain exists to prevent.
pub fn detected_ci_provider(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    const MARKERS: &[(&str, &str)] = &[
        ("github_actions", "GITHUB_ACTIONS"),
        ("gitlab_ci", "GITLAB_CI"),
        ("buildkite", "BUILDKITE"),
        ("circleci", "CIRCLECI"),
        ("jenkins", "JENKINS_URL"),
    ];
    MARKERS
        .iter()
        .find(|(_, marker)| env(marker).is_some_and(|v| !v.is_empty()))
        .map(|(name, _)| *name)
}

/// One way to obtain material.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum SourceKind {
    /// Host environment variables. Probes that each is set.
    Env { names: Vec<String> },
    /// A file on the host, read raw or picked apart as JSON.
    File {
        path: String,
        /// Material field → a JSON path, or a literal (D21): a path serializes
        /// as the bare string it always did, a literal tagged, so path-only
        /// maps keep their resolution keys.
        fields: FieldMap,
        expires: Option<String>,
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
        /// How long the command may run before it is stopped and the source
        /// fails as timed out: [`EXEC_DEFAULT_TIMEOUT`] unless the source sets
        /// `timeout`. How long to wait does not decide which material the
        /// command yields, so it is never serialized: it reaches no
        /// resolution key, and a source that sets it keeps its cached material.
        #[serde(skip)]
        timeout: std::time::Duration,
    },
    /// Host paths and variables exposed in place — a CLI's `~/.config/<tool>`.
    /// Nothing is copied into the credential store.
    Passthrough {
        paths: BTreeMap<String, String>,
        login: Vec<Vec<String>>,
    },
    /// A CI provider's OIDC endpoint. Yields `${id_token}`.
    Oidc { provider: String, audience: String },
    /// A target address.
    ///
    /// The driver of the referenced target decides what this means, so it needs
    /// no syntax of its own: a `credential` target is a delegation, anything else
    /// is a producer whose outputs become material.
    Target { addr: String },
}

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
}

impl InlineKind {
    /// Every kind, in the order the schema lists them.
    pub(crate) const ALL: [InlineKind; 5] = [
        InlineKind::Env,
        InlineKind::File,
        InlineKind::Exec,
        InlineKind::Passthrough,
        InlineKind::Oidc,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            InlineKind::Env => "env",
            InlineKind::File => "file",
            InlineKind::Exec => "exec",
            InlineKind::Passthrough => "passthrough",
            InlineKind::Oidc => "oidc",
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

/// The `provider` spellings an `oidc` source accepts; the parser checks against
/// this list.
pub(crate) const OIDC_PROVIDERS: &[&str] = &["github_actions", "generic"];

impl SourceKind {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Env { .. } => "env",
            Self::File { .. } => "file",
            Self::Exec { .. } => "exec",
            Self::Passthrough { .. } => "passthrough",
            Self::Oidc { .. } => "oidc",
            Self::Target { .. } => "target",
        }
    }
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
    pub fn component(&self) -> Option<&'static str> {
        match &self.kind {
            SourceKind::Env { .. } => Some("auth.env"),
            SourceKind::File { .. } => Some("auth.file"),
            SourceKind::Exec { .. } => Some("auth.exec"),
            SourceKind::Passthrough { .. } => Some("auth.passthrough"),
            SourceKind::Oidc { .. } => Some("auth.oidc"),
            SourceKind::Target { .. } => None,
        }
    }

    /// The source's slice of the declaration, as its component reads it:
    /// the kind's fields, plus what the resolution key leaves out (an exec
    /// source's `timeout`, in milliseconds).
    pub fn config(&self) -> anyhow::Result<serde_json::Value> {
        use anyhow::Context as _;
        let tagged = serde_json::to_value(&self.kind).context("serialize the source")?;
        let mut inner = match tagged {
            serde_json::Value::Object(m) => m
                .into_iter()
                .next()
                .map(|(_, v)| v)
                .unwrap_or(serde_json::Value::Null),
            other => other,
        };
        if let (SourceKind::Exec { timeout, .. }, serde_json::Value::Object(m)) =
            (&self.kind, &mut inner)
        {
            m.insert(
                "timeout_ms".to_string(),
                serde_json::Value::from(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            );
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
            SourceKind::Exec { tools, .. } => tools,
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
            SourceKind::Env { names } => format!("env({})", names.join(",")),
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
            SourceKind::Oidc { provider, .. } => format!("oidc({provider})"),
            SourceKind::Target { addr } => format!("target({addr})"),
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
            SourceKind::Env { names } => format!(
                "set {} in this environment, or add it to the job's secrets",
                names.join(", ")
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
            SourceKind::Oidc { provider, .. } if provider == "github_actions" => {
                "add `permissions: { id-token: write }` to the job".to_string()
            }
            SourceKind::Oidc { provider, .. } => {
                format!("no {provider} OIDC endpoint is present in this environment")
            }
            SourceKind::Target { .. } => {
                "this source is selected by `when`, and no `when` matched here".to_string()
            }
        }
    }

    /// Parse one chain entry.
    ///
    /// A bare string is an address; a dict is an inline source. There is no `ref`
    /// kind to learn, because an address already is one.
    pub fn parse(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::String(addr) => Ok(Self {
                kind: SourceKind::Target { addr: addr.clone() },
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
                     passthrough, oidc. Normally you write `heph.auth.exec([...])` rather than \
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
        let expires = m.get("expires").map(|v| string(v, "expires")).transpose()?;
        let login = m
            .get("login")
            .map(parse_login)
            .transpose()?
            .unwrap_or_default();

        let Some(inline_kind) = InlineKind::parse(&kind_name) else {
            anyhow::bail!(
                "unknown credential source kind {kind_name:?} — core knows env, file, exec, \
                 passthrough and oidc, and nothing else. There is deliberately no per-product \
                 source: a secret manager is `exec` with a field map, or a target when its tool \
                 lives in an environment"
            );
        };
        let kind = match inline_kind {
            InlineKind::Env => {
                let names = strings(
                    m.get("names").ok_or_else(|| {
                        anyhow::anyhow!("an `env` credential source needs `names`")
                    })?,
                    "names",
                )?;
                if names.is_empty() {
                    anyhow::bail!("an `env` credential source needs at least one name");
                }
                reject(
                    m,
                    &["kind", "when", "credentials", "present", "hint", "names"],
                    "env",
                )?;
                SourceKind::Env { names }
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
                    ],
                    "file",
                )?;
                SourceKind::File {
                    path,
                    fields,
                    expires,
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
                        "timeout",
                    ],
                    "exec",
                )?;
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
                    timeout,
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
                let provider = m
                    .get("provider")
                    .map(|v| string(v, "provider"))
                    .transpose()?
                    .unwrap_or_else(|| "github_actions".to_string());
                if !OIDC_PROVIDERS.contains(&provider.as_str()) {
                    anyhow::bail!(
                        "unknown oidc `provider` {provider:?} — heph knows `github_actions` and \
                         `generic` (a token named by variable or file)"
                    );
                }
                let audience = m
                    .get("audience")
                    .map(|v| string(v, "audience"))
                    .transpose()?
                    .unwrap_or_default();
                reject(
                    m,
                    &[
                        "kind",
                        "when",
                        "credentials",
                        "present",
                        "hint",
                        "provider",
                        "audience",
                    ],
                    "oidc",
                )?;
                SourceKind::Oidc { provider, audience }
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
            if items.iter().all(|i| matches!(i, Value::String(_))) {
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

    #[test]
    fn every_listed_oidc_provider_parses_and_a_near_miss_does_not() {
        for p in OIDC_PROVIDERS {
            SourceDecl::parse(&map(&[("kind", s("oidc")), ("provider", s(p))]))
                .unwrap_or_else(|e| panic!("schema lists {p:?}, parser refuses it: {e:#}"));
        }
        for near_miss in ["github", "GitHub_Actions", ""] {
            SourceDecl::parse(&map(&[("kind", s("oidc")), ("provider", s(near_miss))]))
                .expect_err("a near-miss provider must fail");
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
            When::parse("ci:github_actions").expect("parse"),
            When::CiProvider("github_actions".to_string())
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

    #[test]
    fn ci_detection_needs_a_providers_own_marker() {
        let none = |_n: &str| None;
        assert_eq!(detected_ci_provider(&none), None);
        // A bare `CI=true` is not a provider: a shell profile sets it.
        let generic = |n: &str| (n == "CI").then(|| "true".to_string());
        assert_eq!(detected_ci_provider(&generic), None);
        let gha = |n: &str| (n == "GITHUB_ACTIONS").then(|| "true".to_string());
        assert_eq!(detected_ci_provider(&gha), Some("github_actions"));
    }

    #[test]
    fn every_kind_ships_a_hint() {
        let kinds = [
            SourceKind::Env {
                names: vec!["A".to_string()],
            },
            SourceKind::File {
                path: "~/x".to_string(),
                fields: BTreeMap::new(),
                expires: None,
            },
            SourceKind::Exec {
                run: vec!["cloud".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: None,
                tools: vec![],
                env: BTreeMap::new(),
                timeout: EXEC_DEFAULT_TIMEOUT,
            },
            SourceKind::Passthrough {
                paths: BTreeMap::from([("c".to_string(), "~/.cloud".to_string())]),
                login: vec![],
            },
            SourceKind::Oidc {
                provider: "github_actions".to_string(),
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
                timeout: EXEC_DEFAULT_TIMEOUT,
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
                timeout: EXEC_DEFAULT_TIMEOUT,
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
}
