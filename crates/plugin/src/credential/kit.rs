//! What presenters share: the presentation template renderer and the small
//! pieces every wire format needs (the callback argv, a material field under
//! one of its spellings, a JSON answer line).
//!
//! It lives in the SDK because presenters live in several plugins (the builtin
//! auth plugin and the vendor plugins), and a plugin may not reach into another
//! plugin's crate for them.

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
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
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

/// Everything a presentation template resolves against except the files. The
/// files are still being rendered while the templates naming them render, so
/// they are a separate argument rather than a borrow held here. Its `Debug` is
/// as [`PresentRequest`]'s.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RenderCtx<'a> {
    pub material: &'a Material,
    /// The callback argv, when the presentation has a helper: what
    /// `${helper:command}` and `${helper:args}` render.
    pub helper: Option<&'a HelperCall>,
    /// Deferred values the host resolved, by full address.
    pub deferred: &'a BTreeMap<String, String>,
    /// The *declaring* package, which [`render`] normalizes a relative
    /// `${read::v}` against. In a presenter's own config a relative one fails
    /// the run: see [`PresentRequest::package`].
    pub pkg: &'a PkgBuf,
}

impl<'a> RenderCtx<'a> {
    pub fn new(
        material: &'a Material,
        deferred: &'a BTreeMap<String, String>,
        pkg: &'a PkgBuf,
    ) -> Self {
        Self {
            material,
            helper: None,
            deferred,
            pkg,
        }
    }

    /// With the helper of the request, if it has one.
    pub fn with_helper(mut self, helper: Option<&'a HelperCall>) -> Self {
        self.helper = helper;
        self
    }
}

impl std::fmt::Debug for RenderCtx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            material,
            helper,
            deferred,
            pkg,
        } = self;
        f.debug_struct("RenderCtx")
            .field("material", material)
            .field("helper", helper)
            .field("deferred", &super::RedactedValues(deferred.iter()))
            .field("pkg", pkg)
            .finish()
    }
}

/// Substitute a presentation template.
///
/// It makes a single pass (see [`hcore::template`]), so material containing
/// `${` is never interpreted again. A reference to something the presentation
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
        // opens with a quote changes what the line means to its reader. The
        // reader's error would quote its own copy of the file. So the value is
        // refused here, in an error that names the field and never the value.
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
                    "`${{helper:{}}}` needs a `helper` on this presentation",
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
        // A deferred value, such as an ARN or an audience: config that another
        // target owns. The host resolves it before this runs, so the lookup
        // cannot fail for a reference the walk found.
        //
        // The address is normalized against the *declaring* package, the same way
        // the walk normalized it when it keyed the map. Matching on the text
        // instead would resolve `${read::v}` in package `zzz` to the first key in
        // sort order that ends with `:v`, such as `//aaa:v`. The author would get
        // a different producer's bytes with no diagnostic.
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

/// The material fields some templates read, for a presenter's `requires`:
/// every `${field}` and `${netrc:field}`, by its exact name, since a template
/// is case-sensitive. Each is required under that one spelling.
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
            hint: None,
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

/// Refuse a deferred value (`${read://…}`) anywhere in a presenter's config
/// but the fields named in `templates`.
///
/// The host collects every reference in a declaration and resolves it, but
/// substitutes it only where a presenter renders a template: anywhere else
/// the reference would reach the tool verbatim. A presenter whose config
/// takes no template passes `&[]`.
pub fn no_deferred(
    component: &str,
    config: &serde_json::Value,
    templates: &[&str],
) -> anyhow::Result<()> {
    fn walk(v: &serde_json::Value) -> anyhow::Result<()> {
        match v {
            serde_json::Value::String(s) => crate::htspec::reject_deferred_reference(s),
            serde_json::Value::Array(items) => items.iter().try_for_each(walk),
            serde_json::Value::Object(m) => m.values().try_for_each(walk),
            _ => Ok(()),
        }
    }
    let serde_json::Value::Object(fields) = config else {
        return walk(config);
    };
    for (key, v) in fields {
        if !templates.contains(&key.as_str()) {
            walk(v).with_context(|| format!("presenter `{component}`: `{key}`"))?;
        }
    }
    Ok(())
}

/// Check a presentation template at the declaration: its syntax, and that
/// each reference is one a presentation renders. Those are `${<field>}`,
/// `${netrc:<field>}`, `${file:<name>}`, `${helper:command}`,
/// `${helper:args}` and `${read://…}`. `field` names it in the error.
///
/// The check runs on the declaration so that a typo is reported once, at the
/// source, rather than once per consumer at acquisition time.
pub fn check_template(field: &str, raw: &str) -> anyhow::Result<()> {
    use hcore::template::{Piece, RUNTIME_READ_KIND, SRC_KIND};
    let pieces = hcore::template::parse(raw).with_context(|| format!("in `{field}`"))?;
    for piece in &pieces {
        let Piece::Ref(r) = piece else {
            continue;
        };
        match r.kind {
            // A bare `${name}` is a material field. Which fields exist
            // depends on which source wins, so it can only be checked at
            // acquisition. The error there names the credential, the field
            // and the source that produced the material. `${netrc:…}` is a
            // material field too, and render also checks its token rule.
            None | Some(NETRC_KIND) | Some("file") => {}
            // A deferred value, such as an ARN, an audience or a registry:
            // configuration that its producer owns, not this declaration.
            // The host resolves it before the presentation is rendered, and
            // folds the producer into the consumer's key. It is read from a
            // cached artifact, so it must be something you would commit. A
            // token is not.
            Some("read") => {}
            Some("helper") => match r.arg {
                "command" | "args" => {}
                other => anyhow::bail!(
                    "unknown template token `${{helper:{other}}}` in `{field}` — expected \
                     `${{helper:command}}` (the heph binary) or `${{helper:args}}` (the argv \
                     tail that selects the presenter and this credential)"
                ),
            },
            // `${runtime_read:}` is kept out of the cache key, but what a
            // credential presents selects what its consumer may reach.
            Some(RUNTIME_READ_KIND) => anyhow::bail!(
                "`{}` in `{field}`: a credential refuses `${{runtime_read://…}}`, which is kept \
                 out of the cache key. What a credential presents selects what its consumer \
                 reaches, and a runtime read is a label, never a selector: use `${{read://…}}`",
                r.raw
            ),
            // `${src:}` is the sandbox path of an artifact, and a credential
            // has no sandbox. So it is refused rather than resolved to nothing.
            Some(SRC_KIND) => anyhow::bail!(
                "`{}` in `{field}`: a credential has no sandbox, so there is no path for \
                 `${{src://…}}` to name. Use `${{read://…}}` for a producer's contents, or take \
                 the artifact as an ordinary dep on the consumer",
                r.raw
            ),
            Some(other) => anyhow::bail!(
                "unknown template kind {other:?} in `{field}` — a presentation understands \
                 `${{<field>}}` (material), `${{netrc:<field>}}` (material as one netrc token), \
                 `${{file:<name>}}`, `${{helper:command}}`, `${{helper:args}}` and \
                 `${{read://pkg:name}}` (a deferred value). Write a literal `$` as `$$`"
            ),
        }
    }
    Ok(())
}

/// The callback argv the host passes every helper presentation.
pub fn helper_call<'a>(req: &'a PresentRequest, component: &str) -> anyhow::Result<&'a HelperCall> {
    req.helper.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "credential {}: the `{component}` helper has no callback argv — the host passes one \
             for every helper presentation",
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
        hint: None,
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

/// Helper settings, for a declaration's
/// [`helper_fields`](super::PresenterDecl::helper_fields).
pub fn helper_fields(fields: &[(&str, super::HelperFieldType)]) -> Vec<super::HelperField> {
    fields
        .iter()
        .map(|(name, ty)| super::HelperField::new(*name, ty.clone()))
        .collect()
}

/// A path as an environment value.
pub fn path_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `store` and `erase` are the write half of the credential-helper protocols
/// (git's among them). A tool may not write to heph's credential store: the
/// material comes from a declared chain, and accepting a write would let a tool
/// silently substitute an identity. So both succeed and do nothing, which is
/// what the protocols specify for a read-only helper.
pub fn is_write(req: &RespondRequest) -> bool {
    matches!(req.operation.as_deref(), Some("store" | "erase"))
}

/// The first present spelling of a field, or an error naming what the
/// source yields instead.
pub fn require<'a>(m: &'a Material, names: &[&str], what: &str) -> anyhow::Result<&'a str> {
    m.field(names).ok_or_else(|| {
        let named = match names {
            [one] => format!("`{one}`"),
            _ => format!("one of {}", names.join(", ")),
        };
        anyhow::anyhow!(
            "this credential has no {what} — its presenter needs a field named {named}; this \
             source yields {}",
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

/// Asks a credential's presenter for the headers of one GET. An HTTP client
/// inside heph sends it to
/// [`CredentialMount::helper`](crate::driver::CredentialMount::helper), whatever
/// tool the credential is made for.
///
/// These rules are the contract between a presenter and a client. Either one
/// may have another version than the host.
///
/// - A presenter that authenticates HTTP requests answers them and nothing else.
///   It declares [`responds`](crate::credential::PresenterDecl::responds) and
///   [`reads_request`](crate::credential::PresenterDecl::reads_request). Its
///   request body is this one, and its answer is an [`http_helper_answer`]. The
///   host recognizes the answer by its form, and redacts every header value of
///   it.
/// - The request always means a GET of its URL. A client sends no `operation`
///   with it, and a presenter ignores one.
/// - Each side ignores a field that it does not know. So anything that a
///   presenter or a client *must* obey, such as another method, needs a new
///   form of request and never a new field.
/// - The value of a header is always a list of strings.
/// - The client refuses some headers (`hfetch::CredentialHeaders`) and any
///   answer over 64 KiB. Neither limit ever becomes stricter, because a
///   presenter that is already built must continue to work.
/// - A presenter must send no header that selects content. The client's list of
///   refused headers is only a safety net and does not find every such header.
/// - A presenter that does not authenticate the URL, because the credential does
///   not cover it for example, answers with an [`http_helper_refusal`] in place
///   of the headers. The client shows its reason to the user, so the reason
///   quotes no secret and no query of a URL. An error of the presenter is not
///   the same: for the client it is that of a presenter for another tool.
/// - An answer with neither `headers` nor `refused` has the format of another
///   tool. In an answer with both, `refused` counts.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HttpHelperRequest {
    /// The absolute URL, exactly as the client sends it.
    pub uri: String,
}

/// Omits the URL, because its query may hold a secret.
impl std::fmt::Debug for HttpHelperRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpHelperRequest").finish_non_exhaustive()
    }
}

impl HttpHelperRequest {
    pub fn new(uri: impl Into<String>) -> Self {
        Self { uri: uri.into() }
    }

    /// The request body: `{"uri": "..."}`.
    pub fn encode(&self) -> anyhow::Result<String> {
        serde_json::to_string(self).context("encode the HTTP helper's request")
    }

    /// Parse the request from `stdin`. An error does not quote it.
    pub fn parse(stdin: &str) -> anyhow::Result<Self> {
        serde_json::from_str(stdin).map_err(|_quotes_the_request| {
            anyhow::anyhow!("the HTTP helper's request is not a JSON object with a string `uri`")
        })
    }
}

/// The headers of an answer. Each name has its values in the order in which the
/// client sends them.
pub type HttpHelperHeaders = BTreeMap<String, Vec<String>>;

/// A presenter's answer to an [`HttpHelperRequest`]. It has no `Debug`, because
/// the headers are material.
#[derive(PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum HttpHelperAnswer {
    Headers(HttpHelperHeaders),
    /// Why the presenter does not authenticate the request.
    Refused(String),
}

/// The body of an answer. Parsing must ignore an unknown field, as the contract
/// on [`HttpHelperRequest`] says.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct HttpHelperBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    headers: Option<HttpHelperHeaders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

impl HttpHelperBody {
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let mut out = serde_json::to_vec(self).context("encode the HTTP helper's answer")?;
        out.push(b'\n');
        Ok(out)
    }
}

/// Encode the answer to an [`HttpHelperRequest`]:
/// `{"headers": {"Name": ["value"]}}`. A name that is given twice keeps both
/// values.
pub fn http_helper_answer<N: Into<String>, V: Into<String>>(
    headers: impl IntoIterator<Item = (N, V)>,
) -> anyhow::Result<Vec<u8>> {
    let mut all = HttpHelperHeaders::new();
    for (name, value) in headers {
        all.entry(name.into()).or_default().push(value.into());
    }
    HttpHelperBody {
        headers: Some(all),
        refused: None,
    }
    .encode()
}

/// Encode the answer to an [`HttpHelperRequest`] that the presenter does not
/// authenticate: `{"refused": "<reason>"}`. The user reads `reason`, so it must
/// quote no secret and no query of a URL.
pub fn http_helper_refusal(reason: impl Into<String>) -> anyhow::Result<Vec<u8>> {
    HttpHelperBody {
        headers: None,
        refused: Some(reason.into()),
    }
    .encode()
}

/// Parse an answer. This checks only the shape, and fails for an answer in the
/// format of another tool, such as git's. The client decides which headers a
/// request may carry. An error does not quote the answer, because it is
/// material.
pub fn parse_http_helper_answer(answer: &[u8]) -> anyhow::Result<HttpHelperAnswer> {
    match serde_json::from_slice::<HttpHelperBody>(answer) {
        Ok(HttpHelperBody {
            refused: Some(reason),
            ..
        }) => Ok(HttpHelperAnswer::Refused(reason)),
        Ok(HttpHelperBody {
            headers: Some(headers),
            ..
        }) => Ok(HttpHelperAnswer::Headers(headers)),
        // The error of serde_json quotes the answer.
        _ => anyhow::bail!(
            "the HTTP helper's answer is not a JSON object whose `headers` maps each name to \
             a list of values"
        ),
    }
}

#[cfg(test)]
mod http_helper_tests {
    use super::*;

    #[test]
    fn the_request_round_trips_and_ignores_unknown_fields() {
        let req = HttpHelperRequest::new("https://h.example/a b?q=\"1\"");
        let body = req.encode().expect("encode");
        assert_eq!(HttpHelperRequest::parse(&body).expect("parse"), req);
        assert_eq!(
            HttpHelperRequest::parse(r#"{"method":"GET","uri":"https://h.example/"}"#)
                .expect("parse"),
            HttpHelperRequest::new("https://h.example/")
        );
        assert!(!format!("{req:?}").contains("h.example"));
    }

    #[test]
    fn the_answer_round_trips_and_ignores_unknown_fields() {
        let out = http_helper_answer([("B", "2"), ("A", "x \"y\""), ("B", "3")]).expect("encode");
        assert_eq!(
            out,
            b"{\"headers\":{\"A\":[\"x \\\"y\\\"\"],\"B\":[\"2\",\"3\"]}}\n"
        );
        let headers = HttpHelperHeaders::from([
            ("A".to_string(), vec!["x \"y\"".to_string()]),
            ("B".to_string(), vec!["2".to_string(), "3".to_string()]),
        ]);
        let parsed = parse_http_helper_answer(&out).expect("parse");
        assert!(parsed == HttpHelperAnswer::Headers(headers));
        let more = br#"{"expires":"soon","headers":{}}"#;
        let parsed = parse_http_helper_answer(more).expect("parse");
        assert!(parsed == HttpHelperAnswer::Headers(HttpHelperHeaders::new()));
    }

    #[test]
    fn a_refusal_round_trips_and_counts_before_headers() {
        let out = http_helper_refusal("not \"b.example\"").expect("encode");
        assert_eq!(out, b"{\"refused\":\"not \\\"b.example\\\"\"}\n");
        for (answer, reason) in [
            (out.as_slice(), "not \"b.example\""),
            (
                br#"{"headers":{"A":["1"]},"more":1,"refused":"no"}"#.as_slice(),
                "no",
            ),
        ] {
            let parsed = parse_http_helper_answer(answer).expect(reason);
            assert!(
                parsed == HttpHelperAnswer::Refused(reason.to_string()),
                "{reason}"
            );
        }
    }

    /// An error of serde_json quotes the value that it did not expect. Here that
    /// value is a secret, so the error must not pass through.
    #[test]
    fn no_error_quotes_what_it_read() {
        for bad in [
            "",
            "SECRET",
            "\"SECRET\"",
            "[]",
            "{\"uri\": [\"SECRET\"]}",
            "{\"headers\": \"SECRET\"}",
            "{\"headers\": {\"A\": \"SECRET\"}}",
            "{\"refused\": [\"SECRET\"]}",
            "{\"SecretAccessKey\": \"SECRET\"}",
        ] {
            let errors = [
                HttpHelperRequest::parse(bad).expect_err(bad),
                parse_http_helper_answer(bad.as_bytes())
                    .map(|_answer| ())
                    .expect_err(bad),
            ];
            for e in errors {
                assert!(!format!("{e:?}").contains("SECRET"), "{bad}: {e:?}");
            }
        }
    }
}

/// Fixtures for a presenter's unit tests, shared by every plugin that ships
/// one.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::super::{
        AcceptedField, Admission, CheckRequest, Claim, CredentialPresenter, HelperCall,
        HelperField, HelperFieldType, Material, MergeRequest, Merged, PresentRequest,
        PresenterDecl, Rendered, RespondRequest, ServeRequest, ServeResponse,
    };
    use hcore::blocking::block_on;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    /// A helper config setting every one of `fields` to a value of its
    /// declared type.
    pub fn helper_config_sample(fields: &[HelperField]) -> serde_json::Value {
        fields
            .iter()
            .map(|f| {
                let v = match &f.ty {
                    HelperFieldType::String => serde_json::json!("x"),
                    HelperFieldType::Bool => serde_json::json!(true),
                    HelperFieldType::Int => serde_json::json!(1),
                    HelperFieldType::Strings => serde_json::json!(["x"]),
                    HelperFieldType::OneOf(values) => serde_json::json!(values.first()),
                };
                (f.name.clone(), v)
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Assert that a presenter's declared `fields` are exactly the settings
    /// its config type `C` decodes, each with the type it decodes. A config
    /// setting every field to a value of its declared type must decode, and
    /// `C::default()` must serialize to exactly the declared names.
    pub fn assert_helper_fields_decode<C>(fields: &[HelperField])
    where
        C: serde::de::DeserializeOwned + serde::Serialize + Default,
    {
        let sample = helper_config_sample(fields);
        let _decodes: C = C::deserialize(&sample).expect("the declared settings decode");
        let decoded = serde_json::to_value(C::default()).expect("serialize the config");
        let decoded: BTreeSet<&str> = decoded
            .as_object()
            .expect("a config is a struct")
            .keys()
            .map(String::as_str)
            .collect();
        let declared: BTreeSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(declared, decoded, "declared helper fields vs the config's");
    }

    /// A presenter's calls, each run to its end where it is made: for a unit
    /// test of a presenter that waits on nothing. Its methods have the
    /// presenter's names, so a test module whose glob import brings
    /// [`CredentialPresenter`] in shadows it:
    /// `use …::testing::PresenterNow as CredentialPresenter;`.
    pub trait PresenterNow {
        fn name(&self) -> &str;
        fn declaration(&self) -> PresenterDecl;
        fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered>;
        fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>>;
        fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>>;
        fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged>;
        fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>>;
        fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission>;
        fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse>;
    }

    impl<P: CredentialPresenter + ?Sized> PresenterNow for P {
        fn name(&self) -> &str {
            CredentialPresenter::name(self)
        }
        fn declaration(&self) -> PresenterDecl {
            CredentialPresenter::declaration(self)
        }
        fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
            block_on(CredentialPresenter::present(self, req))
        }
        fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
            block_on(CredentialPresenter::requires(self, config))
        }
        fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
            block_on(CredentialPresenter::check(self, req))
        }
        fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
            block_on(CredentialPresenter::merge(self, req))
        }
        fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
            block_on(CredentialPresenter::respond(self, req))
        }
        fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
            block_on(CredentialPresenter::admit(self, req))
        }
        fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
            block_on(CredentialPresenter::serve(self, req))
        }
    }

    /// Material holding these fields.
    pub fn material(pairs: &[(&str, &str)], expires_at: Option<u64>) -> Material {
        Material {
            fields: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            files: BTreeMap::new(),
            expires_at,
            env_digest: None,
            expiry_note: None,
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
        block_on(p.respond(&RespondRequest {
            operation: Some("get".to_string()),
            stdin: stdin.to_string(),
            material: m.clone(),
            config,
        }))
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
            listener: None,
            credential_shims: BTreeMap::new(),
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
        block_on(p.check(&CheckRequest {
            credential: "//auth:c".to_string(),
            config,
            env: owned(env),
            files: owned(files),
        }))
    }
}
