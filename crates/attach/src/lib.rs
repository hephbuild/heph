//! A target's metadata: `doc`, `params`, `attach` and `endpoints`.
//!
//! [`TargetMeta`] travels beside a target's spec (`GetResponse.meta`), never
//! in it, so no driver receives it and nothing of it reaches a hash (I1). A
//! param's *value* reaches the def hash only through the config it is
//! substituted into.
//!
//! Every provider's metadata goes through one check, [`TargetMeta::check`]:
//! BUILD evaluation calls it, and so does the engine when it decodes a
//! plugin's response (I11). It validates patterns without compiling them.
//!
//! Pure: no statics, no IO. The scan ([`Scanner`]) and its caches live here
//! too, owned by whoever constructs the scanner (the engine).

mod doc;
mod endpoint;
mod entry;
mod path;
mod pattern;
mod rows;
mod scan;
#[cfg(test)]
mod scan_tests;
mod template;

pub use doc::{Doc, DocWarning, MAX_DOC_BYTES, MAX_TITLE_CHARS};
pub use endpoint::{EndpointDecl, EndpointSpec, MAX_ENDPOINTS, MAX_PROTOCOL_LEN, is_protocol};
pub use entry::{AttachDecl, AttachEntry, EntryKind, EntryRule, InvalidAttachEntry};
pub use hmodel::endpoint::{EndpointName, InvalidEndpointName};
pub use path::{AttachGlob, InvalidAttachPath, PathRule};
pub use pattern::{AttachPattern, InvalidAttachPattern, MAX_PATTERN_LEN, PatternRule};
pub use rows::{
    Applied, At, EntryGlobs, EntryRow, Expanded, Row, ScanSkip, expand, patterns, sort_dedup,
};
pub use scan::{
    BINARY_PROBE_BYTES, FileSkip, MAX_LINE_BYTES, MAX_MATCHES, MAX_SCAN_BYTES, Match,
    PATTERN_SIZE_LIMIT, PatternFailure, PatternInfo, SET_SIZE_LIMIT, Scan, ScanCounters, Scanner,
    ScannerConfig,
};
pub use template::{BindInput, BindTemplate, InvalidBindTemplate, Part, TemplateRule};

use hmodel::htaddr::{
    Addr, InvalidParamName, InvalidParamValue, MAX_PARAMS, ParamName, ParamValue, parse_addr,
};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;
use std::sync::Arc;

/// The declaration keywords that are a target's metadata: carried beside
/// its spec and never handed to a driver (I1). No driver may declare an
/// option by one of these names, since it would never receive it; the engine
/// refuses such a driver when its plugin registers.
pub const META_KEYS: [&str; 4] = ["doc", "params", "attach", "endpoints"];

/// The most `attach` entries one target may declare.
pub const MAX_ATTACH_ENTRIES: usize = 32;

/// A declared param.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ParamDecl {
    /// The value an address that omits the param gets. `None` makes the param
    /// required, and its target a family (D8).
    pub default: Option<ParamValue>,
}

impl ParamDecl {
    pub fn is_required(&self) -> bool {
        self.default.is_none()
    }
}

/// What a target declares, as declared, before any check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaDecl {
    pub doc: Option<String>,
    /// Name to default, in declaration order.
    pub params: Vec<(String, Option<String>)>,
    pub attach: Vec<AttachDecl>,
    /// In declaration order. Empty is none declared, as for `params`.
    pub endpoints: Vec<EndpointDecl>,
    /// The address args the target takes, in place of its provider's
    /// (`Provider::address_args`): `Some(vec![])` takes none, `None` keeps
    /// the provider's. A provider sets it; a BUILD file cannot. A param may
    /// not share a name with one, nor a bind set one (I3).
    pub address_args: Option<Vec<String>>,
}

/// A target's checked metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetMeta {
    pub doc: Option<Doc>,
    pub params: BTreeMap<ParamName, ParamDecl>,
    pub attach: Vec<AttachEntry>,
    /// Sorted by name, names and default ports distinct.
    pub endpoints: Vec<EndpointSpec>,
    /// The address args the target takes, in place of its provider's
    /// (`Provider::address_args`): `Some` of an empty set takes none, `None`
    /// keeps the provider's. Disjoint from `params`, and no bind sets one
    /// (`None` has no list here to check them against). Like the rest of the
    /// meta it reaches no hash: it only decides which args the engine
    /// accepts on the address.
    pub address_args: Option<BTreeSet<Arc<str>>>,
}

/// Why a declaration is refused.
///
/// A variant that says an inner error in its own text (`params: {0}`,
/// `attach: {0}`) does not also make it its `source`: a reader walking the
/// chain would say it twice.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MetaError {
    #[error("params: {0}")]
    ParamName(InvalidParamName),
    #[error("param `{name}` default: {error}")]
    ParamDefault {
        name: String,
        error: InvalidParamValue,
    },
    #[error("param `{0}` is declared twice")]
    DuplicateParam(String),
    #[error("{0} params declared; at most {MAX_PARAMS} are allowed")]
    TooManyParams(usize),
    #[error("param `{0}` has the name of an address arg of the target; pick another name")]
    ParamIsAddressArg(String),
    #[error("address args: an arg name is empty")]
    EmptyAddressArg,
    #[error("address arg `{0}` is named twice")]
    DuplicateAddressArg(String),
    #[error("{0} attach entries declared; at most {MAX_ATTACH_ENTRIES} are allowed")]
    TooManyEntries(usize),
    #[error("attach: {0}")]
    Attach(InvalidAttachEntry),
    #[error(
        "attach: bind `{key}` is not a declared param; declare it in `params`, e.g. \
         `params = {{\"{key}\": heph.core.param()}}`"
    )]
    BindUndeclared { key: String },
    #[error("attach: bind `{key}` is an address arg of the target, which a bind cannot set")]
    BindAddressArg { key: String },
    #[error("endpoints: {0}")]
    EndpointName(InvalidEndpointName),
    #[error("{0} endpoints declared; at most {MAX_ENDPOINTS} are allowed")]
    TooManyEndpoints(usize),
    #[error("endpoint `{0}` is declared twice")]
    DuplicateEndpoint(String),
    #[error(
        "endpoint `{name}`: protocol `{}` must be 1 to {MAX_PROTOCOL_LEN} lowercase letters, \
         digits or `-`",
        .protocol.escape_debug()
    )]
    EndpointProtocol { name: String, protocol: String },
    #[error("endpoint `{name}`: port {port} is not a port; it must be 1 to 65535")]
    EndpointPort { name: String, port: i64 },
    #[error(
        "endpoints `{first}` and `{second}` both default to port {port}; each endpoint needs its \
         own, or two of them would bind the same one"
    )]
    EndpointPortShared {
        first: String,
        second: String,
        port: u16,
    },
    #[error(
        "endpoint `{name}`: program `{}` is not a target address, e.g. `//pkg:bin`",
        .program.escape_debug()
    )]
    EndpointProgram { name: String, program: String },
}

// By hand, not `#[from]`: that would also make the inner error the source.
impl From<InvalidParamName> for MetaError {
    fn from(e: InvalidParamName) -> Self {
        Self::ParamName(e)
    }
}

impl From<InvalidAttachEntry> for MetaError {
    fn from(e: InvalidAttachEntry) -> Self {
        Self::Attach(e)
    }
}

impl From<InvalidEndpointName> for MetaError {
    fn from(e: InvalidEndpointName) -> Self {
        Self::EndpointName(e)
    }
}

/// One endpoint's own checks: its name, protocol, port and program.
fn check_endpoint(decl: &EndpointDecl) -> Result<EndpointSpec, MetaError> {
    let name = EndpointName::new(&decl.name)?;
    if !is_protocol(&decl.protocol) {
        return Err(MetaError::EndpointProtocol {
            name: decl.name.clone(),
            protocol: decl.protocol.clone(),
        });
    }
    let port = u16::try_from(decl.port)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or_else(|| MetaError::EndpointPort {
            name: decl.name.clone(),
            port: decl.port,
        })?;
    let program = decl
        .program
        .as_deref()
        .map(|p| {
            parse_addr(p).map_err(|_not_an_addr| MetaError::EndpointProgram {
                name: decl.name.clone(),
                program: p.to_owned(),
            })
        })
        .transpose()?;
    Ok(EndpointSpec {
        name,
        protocol: decl.protocol.as_str().into(),
        port,
        program,
    })
}

/// Declared address args as a set, refusing one named twice. An empty name
/// is refused by [`TargetMeta::validate`].
fn address_arg_set(args: &[String]) -> Result<BTreeSet<Arc<str>>, MetaError> {
    let mut set = BTreeSet::new();
    for a in args {
        if !set.insert(Arc::<str>::from(a.as_str())) {
            return Err(MetaError::DuplicateAddressArg(a.clone()));
        }
    }
    Ok(set)
}

/// A checked declaration and what normalizing its doc changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// `None` when nothing is declared: no doc, no params, no attach, no
    /// endpoints, no address args (`None`; `Some(vec![])` declares that the
    /// target takes none). The common target carries no metadata and costs
    /// one `None`.
    pub meta: Option<TargetMeta>,
    pub warnings: Vec<DocWarning>,
}

impl TargetMeta {
    /// `decl` checked: the one check every provider's metadata goes through
    /// (I11), at BUILD evaluation and at ABI decode. Never compiles a pattern
    /// or a glob.
    pub fn check(decl: &MetaDecl) -> Result<Checked, MetaError> {
        let mut warnings = Vec::new();
        let doc = decl
            .doc
            .as_deref()
            .and_then(|d| Doc::normalize(d, &mut warnings));
        if doc.is_none()
            && decl.params.is_empty()
            && decl.attach.is_empty()
            && decl.endpoints.is_empty()
            && decl.address_args.is_none()
        {
            return Ok(Checked {
                meta: None,
                warnings,
            });
        }
        if decl.params.len() > MAX_PARAMS {
            return Err(MetaError::TooManyParams(decl.params.len()));
        }
        let mut params = BTreeMap::new();
        for (name, default) in &decl.params {
            let n = ParamName::new(name)?;
            let default = default
                .as_deref()
                .map(ParamValue::new)
                .transpose()
                .map_err(|error| MetaError::ParamDefault {
                    name: name.clone(),
                    error,
                })?;
            if params.insert(n, ParamDecl { default }).is_some() {
                return Err(MetaError::DuplicateParam(name.clone()));
            }
        }
        if decl.attach.len() > MAX_ATTACH_ENTRIES {
            return Err(MetaError::TooManyEntries(decl.attach.len()));
        }
        let attach = decl
            .attach
            .iter()
            .map(AttachEntry::new)
            .collect::<Result<Vec<_>, _>>()?;
        if decl.endpoints.len() > MAX_ENDPOINTS {
            return Err(MetaError::TooManyEndpoints(decl.endpoints.len()));
        }
        let mut endpoints = decl
            .endpoints
            .iter()
            .map(check_endpoint)
            .collect::<Result<Vec<_>, _>>()?;
        endpoints.sort_by(|a, b| a.name.cmp(&b.name));
        let address_args = decl
            .address_args
            .as_deref()
            .map(address_arg_set)
            .transpose()?;
        let meta = TargetMeta {
            doc,
            params,
            attach,
            endpoints,
            address_args,
        };
        meta.validate()?;
        Ok(Checked {
            meta: Some(meta),
            warnings,
        })
    }

    /// A meta that declares nothing but the address args its target takes:
    /// what a provider returns for a target with no doc, params or attach
    /// that reads its own args rather than its provider's. Empty takes none.
    /// Checked as any meta is; build it once and share the `Arc` rather than
    /// building one per `get`.
    pub fn with_address_args<I, S>(args: I) -> Result<Arc<Self>, MetaError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        let meta = Self {
            address_args: Some(address_arg_set(&args)?),
            ..Self::default()
        };
        meta.validate()?;
        Ok(Arc::new(meta))
    }

    /// The checks across fields: params disjoint from the address args, no
    /// empty address arg, every bind key a declared param and none an
    /// address arg, endpoint names and default ports distinct.
    pub fn validate(&self) -> Result<(), MetaError> {
        if self.params.len() > MAX_PARAMS {
            return Err(MetaError::TooManyParams(self.params.len()));
        }
        if self.attach.len() > MAX_ATTACH_ENTRIES {
            return Err(MetaError::TooManyEntries(self.attach.len()));
        }
        if let Some(args) = &self.address_args {
            if args.iter().any(|a| a.is_empty()) {
                return Err(MetaError::EmptyAddressArg);
            }
            if let Some(p) = self.params.keys().find(|p| args.contains(p.as_str())) {
                return Err(MetaError::ParamIsAddressArg(p.as_str().to_owned()));
            }
        }
        for (key, _) in self.attach.iter().flat_map(AttachEntry::bind) {
            if self.address_args.as_ref().is_some_and(|a| a.contains(key)) {
                return Err(MetaError::BindAddressArg {
                    key: key.to_string(),
                });
            }
            if !self.params.keys().any(|p| p.as_str() == &**key) {
                return Err(MetaError::BindUndeclared {
                    key: key.to_string(),
                });
            }
        }
        if self.endpoints.len() > MAX_ENDPOINTS {
            return Err(MetaError::TooManyEndpoints(self.endpoints.len()));
        }
        // Sorted by name: a duplicate is adjacent.
        if let Some([a, _]) = self
            .endpoints
            .windows(2)
            .find(|w| matches!(w, [a, b] if a.name == b.name))
        {
            return Err(MetaError::DuplicateEndpoint(a.name.as_str().to_owned()));
        }
        // At most 8: the pairs are cheaper than a set.
        for (i, a) in self.endpoints.iter().enumerate() {
            if let Some(b) = self.endpoints.iter().skip(i + 1).find(|b| b.port == a.port) {
                return Err(MetaError::EndpointPortShared {
                    first: a.name.as_str().to_owned(),
                    second: b.name.as_str().to_owned(),
                    port: a.port.get(),
                });
            }
        }
        Ok(())
    }

    /// The title a client shows: the doc's first line, else `name`.
    pub fn title<'a>(meta: Option<&'a Self>, name: &'a str) -> &'a str {
        match meta.and_then(|m| m.doc.as_ref()) {
            Some(d) if !d.title().is_empty() => d.title(),
            _ => name,
        }
    }

    /// Whether a param is required: a target with one is a family (D8).
    pub fn is_family(&self) -> bool {
        self.params.values().any(ParamDecl::is_required)
    }

    /// The required params `addr` does not bind, in name order. Empty for a
    /// target that is not a family, or an address that binds them all.
    pub fn unbound_params(&self, addr: &Addr) -> Vec<ParamName> {
        self.params
            .iter()
            .filter(|(n, d)| d.is_required() && !addr.args.contains_key(n.as_str()))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Every path and glob the entries name, sorted and deduplicated: the
    /// exact `ListedFacts.attach_hint` (D22). Empty when there is no entry.
    pub fn attach_hint(&self) -> Vec<String> {
        attach_hint(&self.attach)
    }

    /// The declaration [`TargetMeta::check`] turns back into this meta: how
    /// a checked meta crosses a seam that checks it again (the plugin ABI,
    /// I11). Params come in name order, and the doc as [`Doc::source`].
    pub fn to_decl(&self) -> MetaDecl {
        MetaDecl {
            doc: self.doc.as_ref().map(Doc::source),
            params: self
                .params
                .iter()
                .map(|(n, d)| {
                    (
                        n.as_str().to_owned(),
                        d.default.as_ref().map(|v| v.as_str().to_owned()),
                    )
                })
                .collect(),
            attach: self.attach.iter().map(AttachEntry::to_decl).collect(),
            endpoints: self.endpoints.iter().map(EndpointSpec::to_decl).collect(),
            address_args: self
                .address_args
                .as_ref()
                .map(|args| args.iter().map(|a| a.to_string()).collect()),
        }
    }
}

/// [`TargetMeta::attach_hint`] for `entries`, for a provider that has them
/// without a meta.
pub fn attach_hint(entries: &[AttachEntry]) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .flat_map(AttachEntry::files)
        .map(|g| g.as_str().to_owned())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether a listed `hint` covers every path `entries` can match, as far as
/// it can be decided without enumerating files: each entry glob is in the
/// hint, or is one file name a hint glob matches, or the hint has `**`. A
/// covering glob that is broader in some other way reads as not covering, so
/// a provider that wants `heph validate` quiet lists the entries' own globs,
/// or a glob over their files.
pub fn hint_covers(hint: &[String], entries: &[AttachEntry]) -> bool {
    if hint.iter().any(|h| h == "**") {
        return true;
    }
    let compiled: Vec<wax::Glob<'_>> = hint.iter().filter_map(|h| wax::Glob::new(h).ok()).collect();
    entries.iter().flat_map(AttachEntry::files).all(|g| {
        hint.iter().any(|h| h == g.as_str())
            || (g.is_literal()
                && compiled
                    .iter()
                    .any(|h| wax::Program::is_match(h, std::path::Path::new(g.as_str()))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htaddr::parse_addr;

    fn params(p: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        p.iter()
            .map(|(n, d)| ((*n).to_owned(), d.map(str::to_owned)))
            .collect()
    }

    fn meta(decl: MetaDecl) -> Result<TargetMeta, MetaError> {
        TargetMeta::check(&decl).map(|c| c.meta.expect("declares something"))
    }

    fn endpoint(name: &str, protocol: &str, port: i64) -> EndpointDecl {
        EndpointDecl {
            name: name.into(),
            protocol: protocol.into(),
            port,
            program: None,
        }
    }

    fn endpoints(e: Vec<EndpointDecl>) -> Result<TargetMeta, MetaError> {
        meta(MetaDecl {
            endpoints: e,
            ..MetaDecl::default()
        })
    }

    /// Two endpoints of one target defaulting to the same port are refused
    /// at declaration: `heph run --endpoint` overrides one port by name and
    /// binds every other at its default, so a shared default would bind one
    /// port twice. Any pair is refused, not only neighbours by name.
    #[test]
    fn endpoints_sharing_a_default_port_are_refused() {
        assert_eq!(
            endpoints(vec![
                endpoint("zz", "delve", 1234),
                endpoint("aa", "gdb-remote", 1234)
            ]),
            Err(MetaError::EndpointPortShared {
                first: "aa".into(),
                second: "zz".into(),
                port: 1234
            })
        );
        assert_eq!(
            endpoints(vec![
                endpoint("aa", "delve", 2345),
                endpoint("mm", "delve", 2346),
                endpoint("zz", "delve", 2345)
            ]),
            Err(MetaError::EndpointPortShared {
                first: "aa".into(),
                second: "zz".into(),
                port: 2345
            })
        );
        let ok = endpoints(vec![
            endpoint("aa", "delve", 2345),
            endpoint("zz", "delve", 2346),
        ])
        .expect("distinct ports");
        assert_eq!(ok.endpoints.len(), 2);
    }

    /// `endpoint_meta_checked`: every shape check on an endpoint, the one
    /// BUILD evaluation and ABI decode both run (I11).
    #[test]
    fn endpoint_meta_checked() {
        let one = |e: EndpointDecl| endpoints(vec![e]);

        // Protocol: 1 to 32 of `[a-z0-9-]`.
        for ok in ["d", "gdb-remote", "v8-inspector", &"a".repeat(32)] {
            one(endpoint("debug", ok, 2345)).expect(ok);
        }
        for bad in ["", &"a".repeat(33), "Delve", "gdb_remote", "dl ve", "dé"] {
            assert_eq!(
                one(endpoint("debug", bad, 2345)),
                Err(MetaError::EndpointProtocol {
                    name: "debug".into(),
                    protocol: bad.into()
                }),
                "{bad:?}"
            );
        }

        // Name: `[a-z][a-z0-9_]{0,31}`.
        for ok in ["d", &format!("d{}", "_".repeat(31))] {
            one(endpoint(ok, "delve", 2345)).expect(ok);
        }
        for bad in ["", "Debug", "1d", "_d", "de-bug", &"d".repeat(33)] {
            assert_eq!(
                one(endpoint(bad, "delve", 2345)),
                Err(MetaError::EndpointName(InvalidEndpointName {
                    name: bad.into()
                })),
                "{bad:?}"
            );
        }

        // Port: 1 to 65535. (A bool or a string never reaches a decl: the
        // builder's `port: int` refuses it, `endpoint_builder_typed`.)
        for ok in [1, 2345, 65535] {
            let m = one(endpoint("debug", "delve", ok)).expect("a port");
            assert_eq!(i64::from(m.endpoints[0].port.get()), ok);
        }
        for bad in [0, 65536, -1, i64::MIN, i64::MAX] {
            assert_eq!(
                one(endpoint("debug", "delve", bad)),
                Err(MetaError::EndpointPort {
                    name: "debug".into(),
                    port: bad
                }),
                "{bad}"
            );
        }

        // Count: 8, not 9.
        let n = |count: i64| -> Vec<EndpointDecl> {
            (0..count)
                .map(|i| endpoint(&format!("e{i}"), "delve", 2000 + i))
                .collect()
        };
        assert_eq!(endpoints(n(8)).expect("8").endpoints.len(), MAX_ENDPOINTS);
        assert_eq!(endpoints(n(9)), Err(MetaError::TooManyEndpoints(9)));

        // Distinct names (distinct default ports: the test below); sorted
        // by name.
        assert_eq!(
            endpoints(vec![
                endpoint("debug", "delve", 1),
                endpoint("debug", "gdb-remote", 2)
            ]),
            Err(MetaError::DuplicateEndpoint("debug".into()))
        );
        let sorted =
            endpoints(vec![endpoint("zz", "delve", 1), endpoint("aa", "delve", 2)]).expect("ok");
        let names: Vec<&str> = sorted.endpoints.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["aa", "zz"]);

        // Program: an absolute target address.
        let with_program = |p: &str| {
            one(EndpointDecl {
                program: Some(p.into()),
                ..endpoint("debug", "gdb-remote", 1234)
            })
        };
        let m = with_program("//parser:test_bin").expect("an address");
        assert_eq!(
            m.endpoints[0].program.as_ref().map(Addr::format).as_deref(),
            Some("//parser:test_bin")
        );
        for bad in ["", "parser/test_bin", "//parser:", "not an address"] {
            assert_eq!(
                with_program(bad),
                Err(MetaError::EndpointProgram {
                    name: "debug".into(),
                    program: bad.into()
                }),
                "{bad:?}"
            );
        }

        // `endpoints = {}` is none declared, as `params = {}` is.
        assert_eq!(
            TargetMeta::check(&MetaDecl::default()).expect("ok").meta,
            None
        );
    }

    /// The validation half of `bind_templates` that needs the target: a key
    /// that is not a declared param, a key equal to an address arg.
    #[test]
    fn bind_keys_are_declared_params() {
        let entry = |key: &str| AttachDecl {
            files: vec!["a_test.go".into()],
            pattern: Some(r"^func (Test\w*)\(".into()),
            bind: [(key.to_owned(), "{symbol}".to_owned())].into(),
            ..AttachDecl::default()
        };
        let decl = |key: &str| MetaDecl {
            params: params(&[("test", None)]),
            attach: vec![entry(key)],
            address_args: Some(vec!["v".into()]),
            ..MetaDecl::default()
        };
        meta(decl("test")).expect("a declared param");
        assert_eq!(
            meta(decl("nope")),
            Err(MetaError::BindUndeclared { key: "nope".into() })
        );
        assert_eq!(
            meta(decl("v")),
            Err(MetaError::BindAddressArg { key: "v".into() })
        );
        // With the provider's args (`None`) there is no list to check a bind
        // against: an undeclared key is still refused as one.
        assert_eq!(
            meta(MetaDecl {
                address_args: None,
                ..decl("v")
            }),
            Err(MetaError::BindUndeclared { key: "v".into() })
        );
    }

    #[test]
    fn params_checked() {
        let too_many: Vec<(String, Option<String>)> =
            (0..=MAX_PARAMS).map(|i| (format!("p{i}"), None)).collect();
        assert_eq!(
            meta(MetaDecl {
                params: too_many,
                ..MetaDecl::default()
            }),
            Err(MetaError::TooManyParams(MAX_PARAMS + 1))
        );
        assert!(matches!(
            meta(MetaDecl {
                params: params(&[("Bad", None)]),
                ..MetaDecl::default()
            }),
            Err(MetaError::ParamName(_))
        ));
        assert!(matches!(
            meta(MetaDecl {
                params: params(&[("x", Some("-k"))]),
                ..MetaDecl::default()
            }),
            Err(MetaError::ParamDefault { .. })
        ));
        assert_eq!(
            meta(MetaDecl {
                params: params(&[("x", None), ("x", Some("1"))]),
                ..MetaDecl::default()
            }),
            Err(MetaError::DuplicateParam("x".into()))
        );
        assert_eq!(
            meta(MetaDecl {
                attach: vec![AttachDecl::file("a"); MAX_ATTACH_ENTRIES + 1],
                ..MetaDecl::default()
            }),
            Err(MetaError::TooManyEntries(MAX_ATTACH_ENTRIES + 1))
        );
    }

    #[test]
    fn families_and_unbound_params() {
        let m = meta(MetaDecl {
            params: params(&[("test", None), ("file", None), ("port", Some("2345"))]),
            ..MetaDecl::default()
        })
        .expect("ok");
        assert!(m.is_family());
        let names = |v: Vec<ParamName>| v.iter().map(|n| n.as_str().to_owned()).collect::<Vec<_>>();
        let addr = |s: &str| parse_addr(s).expect(s);
        assert_eq!(names(m.unbound_params(&addr("//p:t"))), ["file", "test"]);
        assert_eq!(names(m.unbound_params(&addr("//p:t@test=A"))), ["file"]);
        assert!(m.unbound_params(&addr("//p:t@test=A,file=f")).is_empty());

        let all_defaults = meta(MetaDecl {
            params: params(&[("port", Some("2345"))]),
            ..MetaDecl::default()
        })
        .expect("ok");
        assert!(!all_defaults.is_family());
        assert!(all_defaults.unbound_params(&addr("//p:t")).is_empty());
    }

    #[test]
    fn nothing_declared_is_none() {
        let c = TargetMeta::check(&MetaDecl {
            doc: Some("  \n ".into()),
            ..MetaDecl::default()
        })
        .expect("ok");
        assert_eq!(c.meta, None);
        assert_eq!(TargetMeta::title(None, "build"), "build");
        let m = meta(MetaDecl {
            doc: Some("Run test\n\nbody".into()),
            ..MetaDecl::default()
        })
        .expect("ok");
        assert_eq!(TargetMeta::title(Some(&m), "test_run"), "Run test");
    }

    #[test]
    fn hint_is_exact_and_coverage_is_checked() {
        let m = meta(MetaDecl {
            attach: vec![
                AttachDecl::file("b_test.go"),
                AttachDecl::file("./a_test.go"),
                AttachDecl {
                    files: vec!["a_test.go".into(), "**/*.sql".into()],
                    pattern: Some("x".into()),
                    ..AttachDecl::default()
                },
            ],
            ..MetaDecl::default()
        })
        .expect("ok");
        let hint = m.attach_hint();
        assert_eq!(hint, ["**/*.sql", "a_test.go", "b_test.go"]);
        assert!(hint_covers(&hint, &m.attach));
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(hint_covers(&s(&["*_test.go", "**/*.sql"]), &m.attach));
        assert!(hint_covers(&s(&["**"]), &m.attach));
        assert!(!hint_covers(&s(&["*_test.go"]), &m.attach));
        assert!(!hint_covers(&s(&["*.go", "*.sql"]), &m.attach));
        assert!(hint_covers(&[], &[]));
    }

    /// `to_decl` is what checks back into the same meta: every field, every
    /// entry kind, a bind template and a param default.
    #[test]
    fn to_decl_round_trips() {
        let m = meta(MetaDecl {
            doc: Some("  Run one test\n\n    Under the race detector.".into()),
            params: params(&[("test", None), ("port", Some("41234")), ("a", None)]),
            attach: vec![
                AttachDecl::file("main.go"),
                AttachDecl {
                    files: vec!["db/seed.sql".into()],
                    line: Some(3),
                    ..AttachDecl::default()
                },
                AttachDecl {
                    files: vec!["*_test.go".into(), "sub/**/*_test.go".into()],
                    pattern: Some(r"^func (Test\w*)\(".into()),
                    bind: [
                        ("test".to_owned(), "^{symbol}$".to_owned()),
                        ("a".to_owned(), "{file}".to_owned()),
                    ]
                    .into(),
                    ..AttachDecl::default()
                },
            ],
            endpoints: vec![
                EndpointDecl {
                    program: Some("//parser:test_bin".into()),
                    ..endpoint("debug", "gdb-remote", 1234)
                },
                endpoint("inspect", "v8-inspector", 9229),
            ],
            address_args: Some(vec!["tool".into(), "runner".into()]),
        })
        .expect("ok");
        assert_eq!(TargetMeta::check(&m.to_decl()).expect("ok").meta, Some(m));
    }

    /// `Some(vec![])` (takes no address arg) and `None` (takes its
    /// provider's) stay distinct through the check: a decl naming only its
    /// address args, even none, is a meta, not "declares nothing".
    #[test]
    fn address_args_keep_none_and_empty_distinct() {
        let checked = |args: Option<Vec<String>>| {
            TargetMeta::check(&MetaDecl {
                address_args: args,
                ..MetaDecl::default()
            })
            .expect("ok")
            .meta
        };
        assert_eq!(checked(None), None);
        let none = checked(Some(vec![])).expect("a meta");
        assert_eq!(none.address_args, Some(BTreeSet::new()));
        let own = checked(Some(vec!["tool".into(), "runner".into()])).expect("a meta");
        let want: BTreeSet<Arc<str>> = ["runner".into(), "tool".into()].into();
        assert_eq!(own.address_args.as_ref(), Some(&want));
        assert_eq!(
            TargetMeta::check(&own.to_decl()).expect("ok").meta,
            Some(own)
        );

        let built = TargetMeta::with_address_args(Vec::<String>::new()).expect("ok");
        assert_eq!(*built, none);
        let built = TargetMeta::with_address_args(["tool", "runner"]).expect("ok");
        assert_eq!(built.address_args, Some(want));
    }

    #[test]
    fn address_args_checked() {
        // A param may not share an address arg's name.
        assert_eq!(
            meta(MetaDecl {
                params: params(&[("tool", None)]),
                address_args: Some(vec!["tool".into()]),
                ..MetaDecl::default()
            }),
            Err(MetaError::ParamIsAddressArg("tool".into()))
        );
        assert_eq!(
            meta(MetaDecl {
                address_args: Some(vec!["os".into(), "arch".into(), "os".into()]),
                ..MetaDecl::default()
            }),
            Err(MetaError::DuplicateAddressArg("os".into()))
        );
        assert_eq!(
            meta(MetaDecl {
                address_args: Some(vec!["os".into(), String::new()]),
                ..MetaDecl::default()
            }),
            Err(MetaError::EmptyAddressArg)
        );
        assert_eq!(
            TargetMeta::with_address_args(["os", "os"]),
            Err(MetaError::DuplicateAddressArg("os".into()))
        );
        assert_eq!(
            TargetMeta::with_address_args([""]),
            Err(MetaError::EmptyAddressArg)
        );
        // With `None` there is no list here to check a param against.
        meta(MetaDecl {
            params: params(&[("tool", None)]),
            ..MetaDecl::default()
        })
        .expect("ok");
    }
}
