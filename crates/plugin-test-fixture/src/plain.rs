//! Every type of the plugin interface as plain JSON, both ways.
//!
//! The scripts say in this form what the fixture answers. The journal and the
//! recorded files hold in this form what arrived. This crate defines the form
//! itself and does not use the types' serde one. When serde skips a field, the
//! interface drops it, and a recording made with serde would not show that. A
//! struct is destructured without `..`, so a new field does not compile until it
//! is recorded.
//!
//! Absent and empty are different. `null` is absent; `""`, `[]` and `{}` are
//! empty; `{"some": null}` is a value that is there and is itself null. Bytes
//! are text where they are printable UTF-8, and `hex:…` otherwise. Text and
//! bytes over [`LONG`] are recorded as their length and a checksum, and a script
//! writes them as `{"repeat": "x", "times": n}`.

use crate::shape::Shaped;
use anyhow::{Context as _, bail};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType, StructField};
use hmodel::htaddr::{Addr, parse_addr};
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::{self, path};
use hplugin::driver::{
    Demand, DriverField, DriverSchema, MaxAgeLocal, Resources, TargetAddr, Timeout, sandbox,
};
use hplugin::provider::{
    Approval, AttachDecl, CallArgs, EndpointDecl, Evaluated, ListedFacts, MetaDecl, SpecSource,
    State, StateField, StateSchema, TargetSpec,
};
use serde_json::{Map, Value as Json, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::sync::Arc;

/// The longest text or byte string that is recorded whole, in bytes.
pub const LONG: usize = 2048;

/// A type with a plain form. See the module's docs.
pub trait Plain: Shaped + Sized {
    fn to_plain(&self) -> Json;
    fn from_plain(j: &Json) -> anyhow::Result<Self>;

    /// A list of these. It is an array, except for a list of bytes.
    fn list_to_plain(list: &[Self]) -> Json {
        Json::Array(list.iter().map(Plain::to_plain).collect())
    }

    fn list_from_plain(j: &Json) -> anyhow::Result<Vec<Self>> {
        match j {
            Json::Null => Ok(Vec::new()),
            Json::Array(a) => a.iter().map(Self::from_plain).collect(),
            other => bail!("not a list: {other}"),
        }
    }
}

/// The fields of the object `j`. An unknown field is an error. `null` has no
/// fields.
pub fn object<'a>(
    j: &'a Json,
    what: &str,
    known: &[&str],
) -> anyhow::Result<&'a Map<String, Json>> {
    static EMPTY: std::sync::LazyLock<Map<String, Json>> = std::sync::LazyLock::new(Map::new);
    let o = match j {
        Json::Null => return Ok(&EMPTY),
        Json::Object(o) => o,
        other => bail!("{what}: not an object: {other}"),
    };
    if let Some(k) = o.keys().find(|k| !known.contains(&k.as_str())) {
        bail!("{what} has no field {k:?}; it has {known:?}");
    }
    Ok(o)
}

/// Field `name` of `o`; a field that is not there reads as `null`.
pub fn field<T: Plain>(o: &Map<String, Json>, name: &str) -> anyhow::Result<T> {
    T::from_plain(o.get(name).unwrap_or(&Json::Null)).with_context(|| format!("field {name}"))
}

/// A field's name as recorded: `r#type` is `type`.
pub fn plain_name(ident: &'static str) -> &'static str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

fn checksum(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// A list as recorded. For a list of more than 8 items: how many, the first and
/// the last, and the whole list as one text, which [`LONG`] can shorten.
pub fn summed(items: Vec<Json>) -> Json {
    match items.as_slice() {
        [first, .., last] if items.len() > 8 => json!({
            "count": items.len(),
            "first": first,
            "last": last,
            "all": Json::Array(items.clone()).to_string().to_plain(),
        }),
        _ => Json::Array(items),
    }
}

fn repeated(j: &Json) -> anyhow::Result<Option<String>> {
    let Json::Object(o) = j else { return Ok(None) };
    let (Some(Json::String(s)), Some(n)) = (o.get("repeat"), o.get("times")) else {
        bail!("not a text: {j}");
    };
    let n = usize::try_from(n.as_u64().context("`times` is not a count")?)?;
    Ok(Some(s.repeat(n)))
}

impl Plain for u8 {
    fn to_plain(&self) -> Json {
        json!(self)
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        u64::from_plain(j).and_then(|n| Ok(n.try_into()?))
    }
    fn list_to_plain(list: &[Self]) -> Json {
        if list.len() > LONG {
            return json!({"bytes": list.len(), "sum": checksum(list)});
        }
        match std::str::from_utf8(list) {
            Ok(s) if !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') => json!(s),
            _ => {
                let hex: String = list.iter().map(|b| format!("{b:02x}")).collect();
                json!(format!("hex:{hex}"))
            }
        }
    }
    fn list_from_plain(j: &Json) -> anyhow::Result<Vec<Self>> {
        if let Some(s) = j.as_str().and_then(|s| s.strip_prefix("hex:")) {
            let digits: Vec<u32> = s
                .chars()
                .map(|c| c.to_digit(16).context("not a hex digit"))
                .collect::<anyhow::Result<_>>()?;
            return digits
                .chunks(2)
                .map(|p| Ok(p.iter().fold(0, |a, d| a * 16 + d).try_into()?))
                .collect();
        }
        Ok(String::from_plain(j)?.into_bytes())
    }
}

impl Plain for String {
    fn to_plain(&self) -> Json {
        if self.len() > LONG {
            return json!({"chars": self.len(), "sum": checksum(self.as_bytes())});
        }
        json!(self)
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        match j {
            Json::Null => Ok(String::new()),
            Json::String(s) => Ok(s.clone()),
            other => repeated(other)?.with_context(|| format!("not a text: {other}")),
        }
    }
}

macro_rules! number {
    ($($t:ty => $as:ident),* $(,)?) => {$(
        impl Plain for $t {
            fn to_plain(&self) -> Json {
                json!(self)
            }
            fn from_plain(j: &Json) -> anyhow::Result<Self> {
                if j.is_null() {
                    return Ok(Self::default());
                }
                let n = j.$as().with_context(|| format!("not a {}: {j}", stringify!($t)))?;
                Ok(n.try_into()?)
            }
        }
    )*};
}
number!(u16 => as_u64, u32 => as_u64, u64 => as_u64, usize => as_u64, i32 => as_i64,
        i64 => as_i64, bool => as_bool, f64 => as_f64);

impl Plain for Json {
    fn to_plain(&self) -> Json {
        self.clone()
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(j.clone())
    }
}

impl<T: Plain> Plain for Option<T> {
    fn to_plain(&self) -> Json {
        match self.as_ref().map(Plain::to_plain) {
            None => Json::Null,
            Some(Json::Null) => json!({"some": null}),
            Some(there) => there,
        }
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        if j.is_null() {
            return Ok(None);
        }
        let null = *j == json!({"some": null});
        T::from_plain(if null { &Json::Null } else { j }).map(Some)
    }
}

impl<T: Plain> Plain for Vec<T> {
    fn to_plain(&self) -> Json {
        T::list_to_plain(self)
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        T::list_from_plain(j)
    }
}

impl<A: Plain, B: Plain> Plain for (A, B) {
    fn to_plain(&self) -> Json {
        json!([self.0.to_plain(), self.1.to_plain()])
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        let Some([a, b]) = j.as_array().map(Vec::as_slice) else {
            bail!("not a pair: {j}");
        };
        Ok((A::from_plain(a)?, B::from_plain(b)?))
    }
}

macro_rules! map {
    ($($t:ident),*) => {$(
        impl<T: Plain> Plain for $t<String, T> {
            fn to_plain(&self) -> Json {
                Json::Object(self.iter().map(|(k, v)| (k.clone(), v.to_plain())).collect())
            }
            fn from_plain(j: &Json) -> anyhow::Result<Self> {
                match j {
                    Json::Null => Ok(Self::default()),
                    Json::Object(o) => o
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), T::from_plain(v).with_context(|| format!("key {k}"))?)))
                        .collect(),
                    other => bail!("not a map: {other}"),
                }
            }
        }
    )*};
}
map!(HashMap, BTreeMap);

impl Plain for BTreeSet<String> {
    fn to_plain(&self) -> Json {
        json!(self)
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(Vec::from_plain(j)?.into_iter().collect())
    }
}

/// A path and an OS string are recorded as bytes, because they need not be UTF-8.
impl Plain for PathBuf {
    fn to_plain(&self) -> Json {
        u8::list_to_plain(self.as_os_str().as_bytes())
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        std::ffi::OsString::from_plain(j).map(Self::from)
    }
}

impl Plain for std::ffi::OsString {
    fn to_plain(&self) -> Json {
        u8::list_to_plain(self.as_bytes())
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(Self::from_vec(u8::list_from_plain(j)?))
    }
}

impl Plain for std::time::Duration {
    fn to_plain(&self) -> Json {
        json!(u64::try_from(self.as_millis()).unwrap_or(u64::MAX))
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        u64::from_plain(j).map(Self::from_millis)
    }
}

impl Plain for Addr {
    fn to_plain(&self) -> Json {
        json!(self.format())
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        parse_addr(&String::from_plain(j)?)
    }
}

impl Plain for PkgBuf {
    fn to_plain(&self) -> Json {
        json!(self.as_str())
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        String::from_plain(j).map(|s| Self::from(s.as_str()))
    }
}

/// A struct: an object of its fields.
macro_rules! record {
    ($t:ty { $($f:ident),* $(,)? }) => {
        impl $crate::shape::Shaped for $t {
            fn shape() -> $crate::shape::Shape {
                $crate::shape::Shape::Named(stringify!($t), || {
                    $crate::shape::Shape::Fields(vec![$((
                        $crate::plain::plain_name(stringify!($f)),
                        $crate::shape::field(|v: &Self| &v.$f),
                    )),*])
                }, Some($crate::shape::again::<Self>))
            }
        }
        impl $crate::plain::Plain for $t {
            fn to_plain(&self) -> ::serde_json::Value {
                let Self { $($f),* } = self;
                let mut o = ::serde_json::Map::new();
                $(o.insert(
                    $crate::plain::plain_name(stringify!($f)).to_owned(),
                    $crate::plain::Plain::to_plain($f),
                );)*
                ::serde_json::Value::Object(o)
            }
            fn from_plain(j: &::serde_json::Value) -> ::anyhow::Result<Self> {
                let o = $crate::plain::object(
                    j,
                    stringify!($t),
                    &[$($crate::plain::plain_name(stringify!($f))),*],
                )?;
                Ok(Self {
                    $($f: $crate::plain::field(o, $crate::plain::plain_name(stringify!($f)))?,)*
                })
            }
        }
    };
}
pub(crate) use record;

/// The name and the body of an enum's plain form: `"Unit"` or `{"Arm": body}`.
pub fn arm(j: &Json) -> anyhow::Result<(&str, &Json)> {
    match j {
        Json::String(s) => Ok((s, &Json::Null)),
        Json::Object(o) if o.len() == 1 => {
            let (k, v) = o.iter().next().context("an object of one")?;
            Ok((k, v))
        }
        other => bail!("not one arm of an enum: {other}"),
    }
}

/// An enum. The macro takes its unit arms, then its arms with one value, then its
/// arms with fields. `but` names the arms with one value that never cross the
/// protocol.
macro_rules! choice {
    ($t:ty { $($u:ident),*; $($n:ident),*; $($s:ident { $($f:ident),* }),* }) => {
        $crate::plain::choice!($t { $($u),*; $($n),*; $($s { $($f),* }),* } but);
    };
    ($t:ty {
        $($u:ident),*; $($n:ident),*; $($s:ident { $($f:ident),* }),*
    } but $($x:ident),*) => {
        impl $crate::shape::Shaped for $t {
            fn shape() -> $crate::shape::Shape {
                $crate::shape::Shape::Named(stringify!($t), || {
                    $crate::shape::Shape::Arms(vec![
                        $((stringify!($u), None),)*
                        $((stringify!($n), Some($crate::shape::body(|v: &Self| match v {
                            Self::$n(b) => Some(b),
                            _ => None,
                        }))),)*
                        $((stringify!($s), Some($crate::shape::Shape::Fields(vec![$((
                            stringify!($f),
                            $crate::shape::body(|v: &Self| match v {
                                Self::$s { $f, .. } => Some($f),
                                _ => None,
                            }),
                        )),*]))),)*
                    ])
                }, Some($crate::shape::again::<Self>))
            }
        }
        impl $crate::plain::Plain for $t {
            fn to_plain(&self) -> ::serde_json::Value {
                match self {
                    $(Self::$u => ::serde_json::json!(stringify!($u)),)*
                    $(Self::$n(v) => ::serde_json::json!({
                        stringify!($n): $crate::plain::Plain::to_plain(v)
                    }),)*
                    $(Self::$s { $($f),* } => ::serde_json::json!({
                        stringify!($s): { $(stringify!($f): $crate::plain::Plain::to_plain($f)),* }
                    }),)*
                    $(Self::$x(_) => ::serde_json::json!(concat!(stringify!($x), " crossed")),)*
                }
            }
            fn from_plain(j: &::serde_json::Value) -> ::anyhow::Result<Self> {
                let (name, body) = $crate::plain::arm(j)?;
                // Without this, `body` is unused in an enum with only unit arms.
                let _ = body;
                $(if name == stringify!($u) {
                    return Ok(Self::$u);
                })*
                $(if name == stringify!($n) {
                    return Ok(Self::$n($crate::plain::Plain::from_plain(body)?));
                })*
                $(if name == stringify!($s) {
                    let o = $crate::plain::object(body, stringify!($s), &[$(stringify!($f)),*])?;
                    return Ok(Self::$s { $($f: $crate::plain::field(o, stringify!($f))?),* });
                })*
                ::anyhow::bail!("{} has no arm {name:?}", stringify!($t))
            }
        }
    };
}
pub(crate) use choice;

/// Text, a bool and a null are written as they are. Every other value has its
/// type beside it, so that `1`, `1u` and `1.0` are different.
impl Plain for Value {
    fn to_plain(&self) -> Json {
        match self {
            Self::String(s) => s.to_plain(),
            Self::Bool(b) => json!(b),
            Self::Float(f) => json!({"float": f}),
            Self::Int(i) => json!({"int": i}),
            Self::Uint(u) => json!({"uint": u}),
            Self::Null() => Json::Null,
            Self::Map(m) => json!({"map": m.to_plain()}),
            Self::List(l) => l.to_plain(),
            // Its own form, so that it differs from text. A script cannot ask for
            // one, because only heph splits a string into its references.
            Self::Template(t) => json!({"template": t.text()}),
        }
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(match j {
            Json::Null => Self::Null(),
            Json::Bool(b) => Self::Bool(*b),
            Json::String(s) => Self::String(s.clone()),
            Json::Array(_) => Self::List(Vec::from_plain(j)?),
            Json::Object(o) if o.contains_key("repeat") => Self::String(String::from_plain(j)?),
            Json::Object(_) => match arm(j)? {
                ("float", v) => Self::Float(f64::from_plain(v)?),
                ("int", v) => Self::Int(i64::from_plain(v)?),
                ("uint", v) => Self::Uint(u64::from_plain(v)?),
                ("map", v) => Self::Map(HashMap::from_plain(v)?),
                (other, _) => bail!("no value of type {other:?}"),
            },
            Json::Number(n) => bail!("say the type of {n}: {{\"int\": {n}}}"),
        })
    }
}

impl Plain for Box<ParamType> {
    fn to_plain(&self) -> Json {
        (**self).to_plain()
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        ParamType::from_plain(j).map(Box::new)
    }
}
record!(StructField { name, ty });
choice!(ParamType {
    String, Bool, Int, Uint, Float, Null, Any;
    List, Map, Union, Struct, Literal;
    Named { name, fallback }
});

/// A parameter's name.
impl Plain for Cow<'static, str> {
    fn to_plain(&self) -> Json {
        json!(self)
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        String::from_plain(j).map(Cow::Owned)
    }
}
record!(Param { name, ty, default });
record!(FnSignature {
    positional,
    named,
    variadic,
    returns
});

impl Plain for Box<Matcher> {
    fn to_plain(&self) -> Json {
        (**self).to_plain()
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Matcher::from_plain(j).map(Box::new)
    }
}
// The protocol has no arm for `Codegen`: the SDK refuses to send it.
choice!(Matcher {
    ;
    Addr, Label, Driver, Package, PackagePrefix, TreeOutputTo, Or, And, Not;
} but Codegen);

record!(TargetAddr {
    r#ref,
    output,
    filters
});
record!(sandbox::Tool {
    r#ref,
    group,
    hash,
    id
});
choice!(sandbox::Mode { None, Link;; });
record!(sandbox::Dep {
    r#ref,
    mode,
    group,
    runtime,
    hash,
    id
});
choice!(sandbox::EnvValue { Pass; Literal; });
record!(sandbox::Env {
    value,
    hash,
    append,
    append_prefix
});

impl Plain for sandbox::Sandbox {
    fn to_plain(&self) -> Json {
        let sandbox::SandboxParts { tools, deps, env } = self.parts();
        json!({
            "tools": sandbox::Tool::list_to_plain(tools),
            "deps": sandbox::Dep::list_to_plain(deps),
            "env": env.to_plain(),
        })
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        let o = object(j, "Sandbox", &["tools", "deps", "env"])?;
        let mut s = Self::default();
        for t in field::<Vec<sandbox::Tool>>(o, "tools")? {
            s.push_tool(t);
        }
        for d in field::<Vec<sandbox::Dep>>(o, "deps")? {
            s.push_dep(d);
        }
        s.env = field(o, "env")?;
        Ok(s)
    }
}

record!(State {
    package,
    provider,
    state
});
record!(StateField {
    name,
    ty,
    doc,
    required
});
record!(StateSchema { fields });
record!(Approval { required, notice });
record!(AttachDecl {
    files,
    line,
    pattern,
    bind
});
record!(EndpointDecl {
    name,
    protocol,
    port,
    program
});
record!(MetaDecl {
    doc,
    params,
    attach,
    endpoints,
    listed_args
});
record!(DriverField {
    name,
    ty,
    doc,
    required,
    deferred
});
record!(DriverSchema {
    fields,
    accepts_deferred
});
choice!(CallArgs { Options, Other;; });

impl Plain for SpecSource {
    fn to_plain(&self) -> Json {
        let c = self.call();
        json!({
            "file": self.file(),
            "call": [c.start_line, c.start_col, c.end_line, c.end_col],
            "evaluated": self.evaluated().map(|Evaluated { content, args }| json!({
                "content": u8::list_to_plain(&content),
                "args": args.to_plain(),
            })),
        })
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        let o = object(j, "SpecSource", &["file", "call", "evaluated"])?;
        let call: Vec<u32> = field(o, "call")?;
        let [start_line, start_col, end_line, end_col] = call.as_slice() else {
            bail!("`call` is four numbers");
        };
        let s = Self::checked(
            field::<String>(o, "file")?.into(),
            hcore::diagnostic::Span {
                start_line: *start_line,
                start_col: *start_col,
                end_line: *end_line,
                end_col: *end_col,
            },
        )
        .map_err(anyhow::Error::msg)?;
        let Some(e) = o.get("evaluated").filter(|e| !e.is_null()) else {
            return Ok(s);
        };
        let e = object(e, "Evaluated", &["content", "args"])?;
        let content = field::<Vec<u8>>(e, "content")?;
        Ok(s.with_evaluated(Evaluated {
            content: content.as_slice().try_into().context("16 bytes")?,
            args: field(e, "args")?,
        }))
    }
}
record!(TargetSpec {
    addr,
    driver,
    config,
    labels,
    transitive,
    approval,
    source
});

impl Plain for ListedFacts {
    fn to_plain(&self) -> Json {
        let mut plain = json!({
            "labels": self.labels(),
            "driver": self.driver(),
            "has_codegen": self.has_codegen(),
            "attach_hint": self.attach_hint(),
            "family": self.family(),
        });
        // It is of number 3, and the recordings of the older numbers don't have it.
        if let (Some(has_copy), Some(o)) = (self.has_copy(), plain.as_object_mut()) {
            o.insert("has_copy".to_owned(), json!(has_copy));
        }
        plain
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        let known = [
            "labels",
            "driver",
            "has_codegen",
            "attach_hint",
            "family",
            "has_copy",
        ];
        let o = object(j, "ListedFacts", &known)?;
        let mut f = Self::default();
        if let Some(l) = field::<Option<Vec<String>>>(o, "labels")? {
            f = f.with_labels(l);
        }
        if let Some(d) = field::<Option<String>>(o, "driver")? {
            f = f.with_driver(d);
        }
        if let Some(c) = field(o, "has_codegen")? {
            f = f.with_has_codegen(c);
        }
        if let Some(h) = field::<Option<Vec<String>>>(o, "attach_hint")? {
            f = f.with_attach_hint(h);
        }
        if let Some(b) = field(o, "family")? {
            f = f.with_family(b);
        }
        if let Some(c) = field(o, "has_copy")? {
            f = f.with_has_copy(c);
        }
        Ok(f)
    }
}

impl<T: Plain> Plain for Arc<T> {
    fn to_plain(&self) -> Json {
        (**self).to_plain()
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        T::from_plain(j).map(Arc::new)
    }
}

choice!(path::Content { ; FilePath, DirPath, Glob; });
choice!(path::CodegenMode { None, Copy;; InPlace { write_on_failure } });
record!(path::Path {
    content,
    codegen_tree,
    collect
});
record!(targetdef::Output { group, paths });
record!(targetdef::FailureOutput { group, paths });
choice!(targetdef::InputMode { Standard, Link, Tool;; });
choice!(targetdef::InputOrigin {
    Unspecified, Deps, RuntimeDeps, HashDeps, Tools, Scratch, Credentials, Read, Src, Runner,
    RuntimeRead, Driver;;
});
record!(targetdef::Input {
    r#ref,
    mode,
    origin_id,
    annotations,
    hashed,
    runtime,
    origin,
    dep_name
});
choice!(targetdef::DependentsKey { Hashout, Hashin;; });
record!(targetdef::CacheConfig {
    enabled,
    remote_enabled,
    history,
    max_age_local,
    dependents_key
});
choice!(targetdef::Workdir { Caller, TreeRoot, Sandbox, TreePackage;; });

macro_rules! millis {
    ($($t:ident),*) => {$(
        impl Plain for $t {
            fn to_plain(&self) -> Json {
                json!(self.as_millis())
            }
            fn from_plain(j: &Json) -> anyhow::Result<Self> {
                Self::from_millis(u64::from_plain(j)?)
            }
        }
    )*};
}
millis!(Timeout, MaxAgeLocal);

impl Plain for targetdef::Entrypoint {
    fn to_plain(&self) -> Json {
        json!({
            "accepts_args": self.accepts_args,
            "workdir": self.workdir.to_plain(),
            "offers_pty": self.offers_pty,
        })
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        let o = object(j, "Entrypoint", &["accepts_args", "workdir", "offers_pty"])?;
        let e = Self::new(field(o, "accepts_args")?, field(o, "workdir")?);
        Ok(if field(o, "offers_pty")? {
            e.with_pty()
        } else {
            e
        })
    }
}

impl Plain for Resources {
    fn to_plain(&self) -> Json {
        Json::Object(
            self.iter()
                .map(|(p, v)| (p.to_string(), json!(v)))
                .collect(),
        )
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Self::try_from_pairs(BTreeMap::<String, String>::from_plain(j)?)
    }
}
impl Plain for Demand {
    fn to_plain(&self) -> Json {
        Json::Object(
            self.iter()
                .map(|(p, v)| (p.to_string(), json!(v)))
                .collect(),
        )
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Self::try_from_pairs(BTreeMap::<String, u64>::from_plain(j)?)
    }
}

/// The driver's own def: JSON that the script chose and that heph never reads.
impl Plain for Arc<dyn targetdef::RawDef> {
    fn to_plain(&self) -> Json {
        serde_json::to_value(&**self).unwrap_or_else(|e| json!({"unserializable": e.to_string()}))
    }
    fn from_plain(j: &Json) -> anyhow::Result<Self> {
        Ok(Arc::new(j.clone()))
    }
}
record!(targetdef::TargetDef {
    addr,
    labels,
    raw_def,
    inputs,
    outputs,
    failure_outputs,
    support_files,
    cache,
    entrypoint,
    pty,
    hash,
    transparent,
    resources,
    demand,
    timeout,
    strict_references
});
