//! What presenters share: the presentation template renderer and the small
//! pieces every wire format reaches for (the callback argv, a material field
//! under one of its spellings, a JSON answer line).
//!
//! It lives in the SDK because presenters live in several plugins — the
//! builtin auth plugin and the vendor plugins — and a plugin may not reach
//! into another plugin's crate for them.

use super::{
    AcceptedField, EnvName, HelperCall, Material, PresentRequest, RespondRequest, UnknownPresentRef,
};
use anyhow::Context as _;
use hcore::template::Ref;
use hmodel::htpkg::PkgBuf;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `${netrc:<field>}`: a material field written as one netrc token, refused
/// at render when it is empty, holds whitespace or starts with `"`.
pub const NETRC_KIND: &str = "netrc";

/// Why a value cannot be one netrc token: netrc splits on whitespace, and
/// curl reads a leading `"` as a quote. Its `Display` never quotes the value,
/// which may be material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetrcTokenProblem {
    Empty,
    Whitespace,
    LeadingQuote,
}

impl NetrcTokenProblem {
    pub fn of(value: &str) -> Option<Self> {
        if value.is_empty() {
            Some(Self::Empty)
        } else if value.chars().any(char::is_whitespace) {
            Some(Self::Whitespace)
        } else if value.starts_with('"') {
            Some(Self::LeadingQuote)
        } else {
            None
        }
    }
}

impl std::fmt::Display for NetrcTokenProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "is empty",
            Self::Whitespace => "holds whitespace",
            Self::LeadingQuote => "starts with `\"`",
        })
    }
}

/// Everything a presentation template resolves against except the files, which
/// are still being rendered while the templates naming them render — so they
/// stay a separate argument rather than a borrow frozen into this.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    pub material: &'a Material,
    /// The callback argv, when the presentation has a helper: what
    /// `${helper:command}` and `${helper:args}` render.
    pub helper: Option<&'a HelperCall>,
    /// Deferred values the host resolved, by full address.
    pub deferred: &'a BTreeMap<String, String>,
    /// The *declaring* package, which is what a relative `${read::v}` is
    /// normalized against.
    pub pkg: &'a PkgBuf,
}

/// Substitute a presentation template.
///
/// Single-pass by construction (see [`hcore::template`]): material containing
/// `${` is never re-interpreted. A reference to something the presentation
/// does not hold fails with [`UnknownPresentRef`].
pub fn render(
    tmpl: &str,
    ctx: &RenderCtx<'_>,
    files: &BTreeMap<String, PathBuf>,
) -> anyhow::Result<String> {
    let material = ctx.material;
    let unknown = |what: String| anyhow::Error::new(UnknownPresentRef(what));
    let field = |name: &str| {
        material.fields.get(name).ok_or_else(|| {
            unknown(format!(
                "no material field `{name}` — this source yields {}",
                render_names(material.fields.keys())
            ))
        })
    };
    hcore::template::render(tmpl, |r: &Ref<'_>| match r.kind {
        None => field(r.arg).cloned(),
        // A material field written as one netrc token. A netrc line is
        // whitespace-separated, so a value that is empty, holds whitespace or
        // opens with a quote changes what the line means to whichever reader
        // parses it — and that reader's error quotes its own copy of the file.
        // Refused here instead, naming the field and never the value.
        Some(NETRC_KIND) => {
            let value = field(r.arg)?;
            if let Some(problem) = NetrcTokenProblem::of(value) {
                anyhow::bail!(
                    "material field `{}` {problem}, so it cannot be written as a netrc token",
                    r.arg
                );
            }
            Ok(value.clone())
        }
        Some("file") => files
            .get(r.arg)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| {
                unknown(format!(
                    "no presented file `{}` — this credential presents {}",
                    r.arg,
                    render_names(files.keys())
                ))
            }),
        Some("helper") => {
            let helper = ctx.helper.ok_or_else(|| {
                unknown(format!(
                    "`${{helper:{}}}` needs a `helper` dialect on this presentation",
                    r.arg
                ))
            })?;
            match r.arg {
                "command" => Ok(helper.command.to_string_lossy().into_owned()),
                "args" => {
                    Ok(serde_json::to_string(&helper.args).unwrap_or_else(|_e| "[]".to_string()))
                }
                other => Err(unknown(format!("unknown `${{helper:{other}}}`"))),
            }
        }
        // A deferred value: an ARN, an audience — config whose owner is somewhere
        // else. Resolved by the host before this runs, so the lookup cannot fail
        // for a reference the walk found.
        //
        // The address is normalized against the *declaring* package, the same way
        // the walk normalized it when it keyed the map. Matching on the text
        // instead would resolve `${read::v}` in package `zzz` to whichever key
        // happened to end with `:v` — `//aaa:v`, in sort order — and hand the
        // author a different producer's bytes with no diagnostic.
        Some(hcore::template::READ_KIND) => {
            let want = hmodel::htaddr::parse_addr_with_base(r.arg, ctx.pkg)?;
            ctx.deferred.get(&want.format()).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "the host did not resolve `{}` — a deferred value is read before the \
                     presentation is rendered, so this is a bug in heph rather than in the \
                     target's definition",
                    r.raw
                )
            })
        }
        Some(other) => Err(unknown(format!("unknown template kind `{other}`"))),
    })
}

/// The material fields some templates read, for a presenter's `requires`
/// (I14): every `${field}` and `${netrc:field}`, by its exact name, since a
/// template is case-sensitive. Each is required under that one spelling.
pub fn template_requires<'a>(
    templates: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<Vec<AcceptedField>> {
    let mut names = std::collections::BTreeSet::new();
    for tmpl in templates {
        hcore::template::render(tmpl, |r: &Ref<'_>| {
            if matches!(r.kind, None | Some(NETRC_KIND)) {
                names.insert(r.arg.to_string());
            }
            Ok(String::new())
        })?;
    }
    Ok(names
        .into_iter()
        .map(|n| AcceptedField {
            spellings: vec![n.clone()],
            name: n,
            required: true,
        })
        .collect())
}

/// A list of names for a message: `a, b`, or `nothing`.
pub fn render_names<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let v: Vec<&str> = names.map(String::as_str).collect();
    if v.is_empty() {
        "nothing".to_string()
    } else {
        v.join(", ")
    }
}

/// Render an argv the way a config file that is parsed by a shell expects it.
pub fn shell_join(program: &Path, args: &[String]) -> String {
    std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
            {
                a
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A presenter's slice of the declaration, decoded.
pub fn decode_config<T: serde::de::DeserializeOwned>(
    component: &str,
    v: &serde_json::Value,
) -> anyhow::Result<T> {
    T::deserialize(v)
        .with_context(|| format!("decode the configuration of presenter `{component}`"))
}

/// The callback argv the host passes every helper presentation.
pub fn helper_call<'a>(req: &'a PresentRequest, dialect: &str) -> anyhow::Result<&'a HelperCall> {
    req.helper.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "credential {}: the `{dialect}` helper has no callback argv — the host passes one for \
             every helper presentation",
            req.credential
        )
    })
}

/// One accepted material field and its spellings, first present wins.
pub fn accepts(name: &str, spellings: &[&str], required: bool) -> AcceptedField {
    AcceptedField {
        name: name.to_string(),
        spellings: spellings.iter().map(|s| (*s).to_string()).collect(),
        required,
    }
}

/// Exact environment names, for a declaration.
pub fn exact(names: &[&str]) -> Vec<EnvName> {
    names
        .iter()
        .map(|n| EnvName::Exact((*n).to_string()))
        .collect()
}

/// Owned names, for a declaration.
pub fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

/// A path as an environment value.
pub fn path_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `store` and `erase` are the write half of the Docker and git protocols.
/// heph's credential store is not a place a tool may write to — the material
/// comes from a declared chain, and accepting a write would let a tool
/// silently substitute an identity — so they succeed and do nothing, which is
/// what the protocols specify for a read-only helper.
pub fn is_write(req: &RespondRequest) -> bool {
    matches!(req.operation.as_deref(), Some("store" | "erase"))
}

/// The first present spelling of a field, or an error naming what the
/// source yields instead.
pub fn require<'a>(m: &'a Material, names: &[&str], what: &str) -> anyhow::Result<&'a str> {
    m.field(names).ok_or_else(|| {
        anyhow::anyhow!(
            "this credential has no {what} — the {} dialect needs a field named one of {}; this \
             source yields {}",
            what,
            names.join(", "),
            if m.fields.is_empty() {
                "nothing".to_string()
            } else {
                m.fields.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        )
    })
}

/// A Unix time as RFC 3339, for the protocols that want one.
pub fn rfc3339(secs: u64) -> Option<String> {
    let secs = i64::try_from(secs).ok()?;
    chrono::DateTime::from_timestamp(secs, 0).map(|d| d.to_rfc3339())
}

/// One JSON document and its newline: what a helper answer is.
pub fn json_line(doc: &serde_json::Value) -> Vec<u8> {
    format!("{doc}\n").into_bytes()
}

/// Fixtures for a presenter's unit tests, shared by every plugin that ships
/// one.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::super::CredentialPresenter;
    use super::super::{CheckRequest, Claim, HelperCall, Material, PresentRequest, RespondRequest};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// Material holding these fields.
    pub fn material(pairs: &[(&str, &str)], expires_at: Option<u64>) -> Material {
        Material {
            fields: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            files: BTreeMap::new(),
            expires_at,
        }
    }

    /// Parse a helper answer.
    #[expect(clippy::expect_used, reason = "test fixture")]
    pub fn json(b: &[u8]) -> serde_json::Value {
        serde_json::from_slice(b).expect("valid json")
    }

    /// A `get` request to `p`.
    pub fn respond(
        p: &dyn CredentialPresenter,
        m: &Material,
        stdin: &str,
        config: Option<serde_json::Value>,
    ) -> anyhow::Result<Vec<u8>> {
        p.respond(&RespondRequest {
            operation: Some("get".to_string()),
            stdin: stdin.to_string(),
            material: m.clone(),
            config,
        })
    }

    /// A helper answer as text.
    #[expect(clippy::expect_used, reason = "test fixture")]
    pub fn text(b: anyhow::Result<Vec<u8>>) -> String {
        String::from_utf8(b.expect("respond")).expect("utf-8")
    }

    /// The callback argv a test presentation carries.
    pub fn call() -> HelperCall {
        HelperCall {
            command: PathBuf::from("/usr/local/bin/heph"),
            args: vec!["__auth-helper".to_string(), "x".to_string()],
        }
    }

    /// A present request for `credential` with this config.
    pub fn present_req(
        credential: &str,
        config: serde_json::Value,
        m: &Material,
    ) -> PresentRequest {
        PresentRequest {
            credential: credential.to_string(),
            package: "auth".to_string(),
            material: m.clone(),
            config,
            deferred: BTreeMap::new(),
            dir: PathBuf::from("/s/.heph/auth/c"),
            files: BTreeMap::new(),
            helper: Some(call()),
        }
    }

    /// The parse-time check of one presentation of `//auth:c` with this
    /// presenter config, beside these `env` and `files` templates.
    pub fn check(
        p: &dyn CredentialPresenter,
        config: serde_json::Value,
        env: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> anyhow::Result<Vec<Claim>> {
        let owned = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        p.check(&CheckRequest {
            credential: "//auth:c".to_string(),
            config,
            env: owned(env),
            files: owned(files),
        })
    }
}
