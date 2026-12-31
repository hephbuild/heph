//! Declarative signatures for plugin-exposed functions.
//!
//! A [`FnSignature`] describes a function's typed inputs and its typed return
//! value, with the same value kinds as [`Value`]. An input is positional or named,
//! and is required or has a default. The engine checks each call while it evaluates
//! a BUILD file ([`FnSignature::validate_args`] / [`FnSignature::validate_return`]).
//! A typo, a missing argument, a wrong type or a wrong number of arguments is an
//! error that names the function and the parameter.

use super::Value;
use std::borrow::Cow;
use std::collections::HashMap;

/// The type of a parameter or a return value, with the same kinds as [`Value`]. A
/// container kind has one element type for all its elements.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum ParamType {
    String,
    Bool,
    Int,
    Uint,
    Float,
    Null,
    /// A list whose elements all have this type.
    List(Box<ParamType>),
    /// A map with string keys, whose values all have this type.
    Map(Box<ParamType>),
    /// Accepts any one of several types, e.g. `cache` being `bool | map[bool]`.
    /// Rendered as the members joined by ` | `. It matches if any member matches,
    /// except for a dict that has a tag.
    ///
    /// A tag is a struct field typed as one [`ParamType::Literal`]. When a dict has
    /// the tags of a struct member, with their literals, only the members with those
    /// tags are checked. Otherwise a less strict member could accept a mistake inside
    /// the member that the dict names.
    Union(Vec<ParamType>),
    /// A record with a fixed set of named fields, each with its own type. A
    /// [`ParamType::Map`] has any keys and one value type instead. All fields are
    /// optional: a value matches if every key it has is a known field, with a value
    /// of the type of that field.
    Struct(Vec<StructField>),
    /// Exactly this string. Rendered with quotes (`"caller"`). A closed set of
    /// strings, such as `workdir` of the exec driver, is a [`ParamType::Union`] of
    /// literals ([`ParamType::one_of`]), rendered `"caller" | "tree_root" | …`.
    Literal(String),
    /// The type that a registry defines under `name`. It is known only after every
    /// plugin has registered, for example a type built from what the registered
    /// components declare.
    ///
    /// Until it is resolved ([`ParamType::resolve_named`]), it renders, matches and
    /// describes a mismatch as `fallback` does. So a signature read outside a registry
    /// (a unit test, a plugin that checks its own call) is checked as `fallback`. That
    /// check must never be stricter than the resolved type.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Named {
        name: String,
        fallback: Box<ParamType>,
    },
    /// Any value. A parameter of a Starlark plugin has this type when it has no
    /// annotation, or one with no counterpart here (`heph.types.*`, a callable, an
    /// alias).
    ///
    /// The plugin protocol sends it as a type with no kind set. A receiver also reads a
    /// kind that it does not know as `Any`, so a newer sender does not break it.
    Any,
}

/// One named field of a [`ParamType::Struct`].
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct StructField {
    pub name: String,
    pub ty: ParamType,
}

impl StructField {
    pub fn new(name: impl Into<String>, ty: ParamType) -> StructField {
        StructField {
            name: name.into(),
            ty,
        }
    }
}

impl ParamType {
    /// `list[T]`.
    pub fn list(inner: ParamType) -> ParamType {
        ParamType::List(Box::new(inner))
    }

    /// `map[T]`, with string keys.
    pub fn map(value: ParamType) -> ParamType {
        ParamType::Map(Box::new(value))
    }

    /// A union that accepts any of `types`. A single member is returned as itself.
    ///
    /// A member that is itself a union is replaced by its members, and a repeated
    /// member is dropped. So `null | ("a" | "b")` is `null | "a" | "b"`, and
    /// `a | (a | b)` is `a | b`. A mismatch message then finds every container member
    /// at one level.
    pub fn union(types: Vec<ParamType>) -> ParamType {
        let mut flat: Vec<ParamType> = Vec::with_capacity(types.len());
        let mut add = |t: ParamType| {
            if !flat.contains(&t) {
                flat.push(t);
            }
        };
        for t in types {
            match t {
                ParamType::Union(inner) => inner.into_iter().for_each(&mut add),
                t => add(t),
            }
        }
        if flat.len() == 1
            && let Some(only) = flat.pop()
        {
            return only;
        }
        ParamType::Union(flat)
    }

    /// Exactly the string `s`.
    pub fn literal(s: impl Into<String>) -> ParamType {
        ParamType::Literal(s.into())
    }

    /// A closed set of strings: a union with one [`ParamType::Literal`] for each
    /// string, or the literal alone when there is only one.
    pub fn one_of<S: Into<String>>(literals: impl IntoIterator<Item = S>) -> ParamType {
        ParamType::union(literals.into_iter().map(ParamType::literal).collect())
    }

    /// The type that a registry defines as `name`, and `fallback` until it is
    /// resolved ([`ParamType::Named`]).
    pub fn named(name: impl Into<String>, fallback: ParamType) -> ParamType {
        ParamType::Named {
            name: name.into(),
            fallback: Box::new(fallback),
        }
    }

    /// Replace every [`ParamType::Named`] in this type by its definition:
    /// `define(name)`, or its own fallback when `define` has none. A definition is
    /// not resolved again, so `define` must return a type without a `Named`. The
    /// readers of a resolved type expect none.
    pub fn resolve_named(&mut self, define: &impl Fn(&str) -> Option<ParamType>) {
        match self {
            ParamType::Named { name, fallback } => {
                let resolved = match define(name) {
                    Some(t) => t,
                    None => {
                        let mut t = std::mem::replace(fallback.as_mut(), ParamType::Null);
                        t.resolve_named(define);
                        t
                    }
                };
                *self = resolved;
            }
            ParamType::List(inner) | ParamType::Map(inner) => inner.resolve_named(define),
            ParamType::Union(types) => {
                types.iter_mut().for_each(|t| t.resolve_named(define));
                // `union` replaces a member that resolved to a union by its members.
                if types.iter().any(|t| matches!(t, ParamType::Union(_))) {
                    *self = ParamType::union(std::mem::take(types));
                }
            }
            ParamType::Struct(fields) => fields.iter_mut().for_each(|f| f.ty.resolve_named(define)),
            ParamType::String
            | ParamType::Bool
            | ParamType::Int
            | ParamType::Uint
            | ParamType::Float
            | ParamType::Null
            | ParamType::Literal(_)
            | ParamType::Any => {}
        }
    }

    /// Whether a [`ParamType::Named`] appears anywhere in this type.
    pub fn has_named(&self) -> bool {
        match self {
            ParamType::Named { .. } => true,
            ParamType::List(inner) | ParamType::Map(inner) => inner.has_named(),
            ParamType::Union(types) => types.iter().any(ParamType::has_named),
            ParamType::Struct(fields) => fields.iter().any(|f| f.ty.has_named()),
            ParamType::String
            | ParamType::Bool
            | ParamType::Int
            | ParamType::Uint
            | ParamType::Float
            | ParamType::Null
            | ParamType::Literal(_)
            | ParamType::Any => false,
        }
    }

    /// A struct with the given `(name, type)` fields.
    pub fn strukt(fields: Vec<(&str, ParamType)>) -> ParamType {
        ParamType::Struct(
            fields
                .into_iter()
                .map(|(name, ty)| StructField {
                    name: name.to_string(),
                    ty,
                })
                .collect(),
        )
    }

    /// Human-readable name used in rendered signatures and error messages.
    pub fn render(&self) -> String {
        match self {
            ParamType::String => "string".to_string(),
            ParamType::Bool => "bool".to_string(),
            ParamType::Int => "int".to_string(),
            ParamType::Uint => "uint".to_string(),
            ParamType::Float => "float".to_string(),
            ParamType::Null => "null".to_string(),
            ParamType::List(inner) => format!("list[{}]", inner.render()),
            ParamType::Map(value) => format!("map[{}]", value.render()),
            ParamType::Union(types) => types
                .iter()
                .map(ParamType::render)
                .collect::<Vec<_>>()
                .join(" | "),
            ParamType::Struct(fields) => {
                let rendered = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, f.ty.render()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("struct({rendered})")
            }
            ParamType::Literal(l) => format!("{l:?}"),
            ParamType::Named { fallback, .. } => fallback.render(),
            ParamType::Any => "any".to_string(),
        }
    }

    /// The string literals that this type accepts as the value itself, once each, in
    /// order. It looks inside unions, but not inside containers: a list or a map of
    /// literals gives none.
    pub fn literals(&self) -> Vec<&str> {
        match self {
            ParamType::Literal(l) => vec![l.as_str()],
            ParamType::Named { fallback, .. } => fallback.literals(),
            ParamType::Union(types) => {
                let mut out: Vec<&str> = Vec::new();
                for l in types.iter().flat_map(ParamType::literals) {
                    if !out.contains(&l) {
                        out.push(l);
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Whether `v` matches this type, with all its elements. An empty list or map
    /// matches any element type.
    pub fn matches(&self, v: &Value) -> bool {
        match self {
            ParamType::Union(types) => return Self::judges(types, v).any(|t| t.matches(v)),
            ParamType::Named { fallback, .. } => return fallback.matches(v),
            _ => {}
        }
        match (self, v) {
            (ParamType::Any, _) => true,
            (ParamType::String, Value::String(_) | Value::Template(_)) => true,
            (ParamType::Literal(l), Value::String(s)) => l == s,
            (ParamType::Bool, Value::Bool(_)) => true,
            // The size of a whole number decides its variant: one from a BUILD file is
            // a `Uint` only above `i64::MAX`.
            (ParamType::Int, Value::Int(_) | Value::Uint(_)) => true,
            (ParamType::Uint, Value::Int(i)) => *i >= 0,
            (ParamType::Uint, Value::Uint(_)) => true,
            (ParamType::Float, Value::Float(_)) => true,
            (ParamType::Null, Value::Null()) => true,
            (ParamType::List(inner), Value::List(items)) => items.iter().all(|e| inner.matches(e)),
            (ParamType::Map(value), Value::Map(m)) => m.values().all(|e| value.matches(e)),
            // Fields are optional, so a missing key is fine. An unknown key fails.
            (ParamType::Struct(fields), Value::Map(m)) => m.iter().all(|(k, v)| {
                fields
                    .iter()
                    .find(|f| &f.name == k)
                    .is_some_and(|f| f.ty.matches(v))
            }),
            _ => false,
        }
    }

    /// The text after "got" in the message for a `v` that does not match this type.
    ///
    /// - A scalar is named by its kind. A string is quoted instead where literals are
    ///   accepted, because "expected \"a\" | \"b\", got string" does not show the
    ///   mistake.
    /// - A list or a map also names the first entry that does not match and what it
    ///   holds, `map (`helper`: "cluster")`. So the user finds a typo deep in a dict
    ///   without reading the whole type.
    ///
    /// A quoted string is cut at 64 characters.
    pub fn describe_mismatch(&self, v: &Value) -> String {
        match v {
            Value::Map(_) | Value::List(_) => match self.first_mismatch(v) {
                Some((path, what)) => format!("{} (`{path}`: {what})", value_kind(v)),
                None => value_kind(v).to_string(),
            },
            _ => self.describe_leaf(v),
        }
    }

    /// A scalar mismatch: the string itself where literals are accepted,
    /// otherwise the value's kind.
    fn describe_leaf(&self, v: &Value) -> String {
        match v {
            Value::String(s) if !self.literals().is_empty() => format!("{:?}", capped(s)),
            _ => value_kind(v).to_string(),
        }
    }

    /// The path to the first entry of container `v` that does not match, and what is
    /// there. Map keys are visited in sorted order, so the answer does not depend on
    /// hash order.
    ///
    /// `None` when the container itself has the wrong shape. Also `None` when more
    /// than one member of a union could check `v`, because the wrong member would name
    /// the wrong entry. Those members are the ones that its tag picks
    /// ([`Self::tag_agrees`]), or without a tag, the ones with its shape.
    fn first_mismatch(&self, v: &Value) -> Option<(String, String)> {
        let ty = match self {
            ParamType::Named { fallback, .. } => return fallback.first_mismatch(v),
            ParamType::Union(types) => {
                let mut fits = Self::judges(types, v).filter(|t| t.holds_shape_of(v));
                let only = fits.next()?;
                if fits.next().is_some() {
                    return None;
                }
                only
            }
            ty => ty,
        };
        let step = |seg: String, ty: &ParamType, e: &Value| match ty.first_mismatch(e) {
            Some((rest, what)) => (join_path(seg, &rest), what),
            None => (seg, ty.describe_leaf(e)),
        };
        match (ty, v) {
            (ParamType::List(inner), Value::List(items)) => items
                .iter()
                .enumerate()
                .find(|(_, e)| !inner.matches(e))
                .map(|(i, e)| step(format!("[{i}]"), inner, e)),
            (ParamType::Map(inner), Value::Map(m)) => sorted(m)
                .into_iter()
                .find(|(_, e)| !inner.matches(e))
                .map(|(k, e)| step(capped(k).into_owned(), inner, e)),
            (ParamType::Struct(fields), Value::Map(m)) => {
                sorted(m).into_iter().find_map(|(k, e)| {
                    match fields.iter().find(|f| &f.name == k) {
                        None => Some((capped(k).into_owned(), "unknown field".to_string())),
                        Some(f) if !f.ty.matches(e) => Some(step(capped(k).into_owned(), &f.ty, e)),
                        Some(_) => None,
                    }
                })
            }
            _ => None,
        }
    }

    /// Whether `v` has the container shape this (non-union) type describes.
    fn holds_shape_of(&self, v: &Value) -> bool {
        match self {
            ParamType::Named { fallback, .. } => fallback.holds_shape_of(v),
            _ => matches!(
                (self, v),
                (ParamType::List(_), Value::List(_))
                    | (ParamType::Map(_) | ParamType::Struct(_), Value::Map(_))
            ),
        }
    }

    /// The members of a union with `types` that check `v`: the ones that its tag
    /// picks ([`Self::tag_agrees`]), or every member when it picks none. So a mistake
    /// inside the member that a dict names is not accepted by another member that takes
    /// any dict.
    pub fn judges<'a>(types: &'a [ParamType], v: &Value) -> impl Iterator<Item = &'a ParamType> {
        let tagged = types.iter().any(|t| t.tag_agrees(v));
        types.iter().filter(move |t| !tagged || t.tag_agrees(v))
    }

    /// Whether this is a struct with a tag, and dict `v` has every tag field with its
    /// literal. A tag is a field typed as a single [`ParamType::Literal`].
    ///
    /// In a union of structs, `v` then names this member: `{"kind": "a", …}` against
    /// `struct(kind: "a", …) | struct(kind: "b", …)`. Only the members that `v` names
    /// check it, so a message can name a mismatch inside one.
    fn tag_agrees(&self, v: &Value) -> bool {
        let (ParamType::Struct(fields), Value::Map(m)) = (self, v) else {
            return false;
        };
        let mut tags = fields
            .iter()
            .filter_map(|f| match &f.ty {
                ParamType::Literal(l) => Some((&f.name, l)),
                _ => None,
            })
            .peekable();
        tags.peek().is_some()
            && tags.all(|(name, l)| matches!(m.get(name), Some(Value::String(s)) if s == l))
    }
}

/// The value-kind name of `v`, for error messages.
fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) | Value::Template(_) => "string",
        Value::Bool(_) => "bool",
        Value::Int(_) | Value::Uint(_) => "int",
        Value::Float(_) => "float",
        Value::Null() => "null",
        Value::Map(_) => "map",
        Value::List(_) => "list",
    }
}

/// The longest user string a mismatch message quotes, in characters.
const QUOTE_CAP: usize = 64;

/// `s`, cut to [`QUOTE_CAP`] characters with a trailing `…` when longer.
fn capped(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().nth(QUOTE_CAP).is_some() {
        let mut out: String = s.chars().take(QUOTE_CAP).collect();
        out.push('…');
        out.into()
    } else {
        s.into()
    }
}

/// `m`'s entries in key order, so a message does not depend on hash order.
fn sorted(m: &HashMap<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<(&String, &Value)> = m.iter().collect();
    entries.sort_unstable_by_key(|(k, _)| *k);
    entries
}

/// `inner` appended to the path `outer`: `a` + `b` is `a.b`, `a` + `[0]` is
/// `a[0]`.
fn join_path(outer: String, inner: &str) -> String {
    if inner.starts_with('[') {
        outer + inner
    } else {
        format!("{outer}.{inner}")
    }
}

/// One declared parameter. `default == None` means required.
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Param {
    /// A name from a string literal is borrowed, so it allocates nothing. A name known
    /// only at run time, from a script or from another process, is owned and freed with
    /// the signature.
    pub name: Cow<'static, str>,
    pub ty: ParamType,
    pub default: Option<Value>,
}

impl Param {
    /// A required parameter (no default).
    pub fn required(name: impl Into<Cow<'static, str>>, ty: ParamType) -> Param {
        Param {
            name: name.into(),
            ty,
            default: None,
        }
    }

    /// An optional parameter. Its value is `default` when the call omits it.
    pub fn optional(name: impl Into<Cow<'static, str>>, ty: ParamType, default: Value) -> Param {
        Param {
            name: name.into(),
            ty,
            default: Some(default),
        }
    }
}

/// The declarative signature of a plugin-exposed function.
///
/// `variadic`, when set, takes the positional arguments after the declared
/// `positional` ones, as in `f(a, b, c)` of Go's `path.Join`. Each is checked against
/// the type of the variadic parameter and passed on as its own positional argument.
/// Without `variadic`, an extra positional argument is an error.
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct FnSignature {
    pub positional: Vec<Param>,
    pub named: Vec<Param>,
    pub variadic: Option<Param>,
    pub returns: ParamType,
}

impl FnSignature {
    /// A function that takes nothing and returns `returns`.
    pub fn returning(returns: ParamType) -> FnSignature {
        FnSignature {
            positional: Vec::new(),
            named: Vec::new(),
            variadic: None,
            returns,
        }
    }

    pub fn with_positional(mut self, positional: Vec<Param>) -> Self {
        self.positional = positional;
        self
    }

    pub fn with_named(mut self, named: Vec<Param>) -> Self {
        self.named = named;
        self
    }

    pub fn with_variadic(mut self, variadic: Param) -> Self {
        self.variadic = Some(variadic);
        self
    }

    /// Render as `name(p1: type, opt?: type, *rest: type, k1: type) -> ret` for
    /// `inspect functions`. The name of a parameter with a default ends with `?`, as in
    /// TypeScript and LSP. So the reader sees that it is optional without its default.
    pub fn render(&self, name: &str) -> String {
        let render_param = |p: &Param| {
            let opt = if p.default.is_some() { "?" } else { "" };
            format!("{}{}: {}", p.name, opt, p.ty.render())
        };
        let params = self
            .positional
            .iter()
            .map(render_param)
            // `*name` already says zero or more, so a variadic never gets a `?`.
            .chain(
                self.variadic
                    .iter()
                    .map(|p| format!("*{}: {}", p.name, p.ty.render())),
            )
            .chain(self.named.iter().map(render_param))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{name}({params}) -> {}", self.returns.render())
    }

    /// Validate a call's arguments against this signature, and return them with the
    /// defaults filled in. Fails on too many arguments, a missing required one, an
    /// unknown named one or a wrong type. Every error names `fn_display` and the
    /// parameter.
    pub fn validate_args(
        &self,
        fn_display: &str,
        positional: Vec<Value>,
        mut named: HashMap<String, Value>,
    ) -> anyhow::Result<(Vec<Value>, HashMap<String, Value>)> {
        if self.variadic.is_none() && positional.len() > self.positional.len() {
            anyhow::bail!(
                "{fn_display}: expected at most {} positional argument(s), got {}",
                self.positional.len(),
                positional.len()
            );
        }

        let mut pos = positional.into_iter();
        let mut out_positional = Vec::with_capacity(self.positional.len());
        for param in &self.positional {
            match pos.next() {
                Some(v) => {
                    if !param.ty.matches(&v) {
                        anyhow::bail!(
                            "{fn_display}: positional argument `{}` expected {}, got {}",
                            param.name,
                            param.ty.render(),
                            param.ty.describe_mismatch(&v)
                        );
                    }
                    out_positional.push(v);
                }
                None => match &param.default {
                    Some(d) => out_positional.push(d.clone()),
                    None => anyhow::bail!(
                        "{fn_display}: missing required positional argument `{}`",
                        param.name
                    ),
                },
            }
        }

        // The variadic parameter takes the remaining positional arguments. Each is
        // checked alone and stays its own positional argument.
        if let Some(var) = &self.variadic {
            for v in pos {
                if !var.ty.matches(&v) {
                    anyhow::bail!(
                        "{fn_display}: variadic argument `{}` expected {}, got {}",
                        var.name,
                        var.ty.render(),
                        var.ty.describe_mismatch(&v)
                    );
                }
                out_positional.push(v);
            }
        }

        let mut out_named = HashMap::with_capacity(self.named.len());
        for param in &self.named {
            match named.remove_entry(&*param.name) {
                Some((key, v)) => {
                    if !param.ty.matches(&v) {
                        anyhow::bail!(
                            "{fn_display}: argument `{}` expected {}, got {}",
                            param.name,
                            param.ty.render(),
                            param.ty.describe_mismatch(&v)
                        );
                    }
                    out_named.insert(key, v);
                }
                None => match &param.default {
                    Some(d) => {
                        out_named.insert(param.name.to_string(), d.clone());
                    }
                    None => {
                        anyhow::bail!("{fn_display}: missing required argument `{}`", param.name)
                    }
                },
            }
        }

        if !named.is_empty() {
            // Sorted: a `HashMap`'s order changes from call to call.
            let mut unknown: Vec<String> = named.keys().map(|k| format!("`{k}`")).collect();
            unknown.sort_unstable();
            anyhow::bail!(
                "{fn_display}: unknown keyword argument{} {}",
                if unknown.len() == 1 { "" } else { "s" },
                unknown.join(", ")
            );
        }

        Ok((out_positional, out_named))
    }

    /// [`ParamType::resolve_named`] over every parameter's type and the
    /// return type.
    pub fn resolve_named(&mut self, define: &impl Fn(&str) -> Option<ParamType>) {
        self.positional
            .iter_mut()
            .chain(self.named.iter_mut())
            .chain(self.variadic.iter_mut())
            .for_each(|p| p.ty.resolve_named(define));
        self.returns.resolve_named(define);
    }

    /// Whether any parameter's type or the return type holds a
    /// [`ParamType::Named`].
    pub fn has_named(&self) -> bool {
        self.positional
            .iter()
            .chain(&self.named)
            .chain(&self.variadic)
            .any(|p| p.ty.has_named())
            || self.returns.has_named()
    }

    /// Validate a function's return value against its declared return type.
    pub fn validate_return(&self, fn_display: &str, v: &Value) -> anyhow::Result<()> {
        if !self.returns.matches(v) {
            anyhow::bail!(
                "{fn_display}: return value expected {}, got {}",
                self.returns.render(),
                self.returns.describe_mismatch(v)
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig_one_string() -> FnSignature {
        FnSignature {
            positional: vec![Param::required("pattern", ParamType::String)],
            named: vec![],
            variadic: None,
            returns: ParamType::list(ParamType::String),
        }
    }

    #[test]
    fn union_renders_and_matches_any_member() {
        let ty = ParamType::union(vec![ParamType::Bool, ParamType::map(ParamType::Bool)]);
        assert_eq!(ty.render(), "bool | map[bool]");
        assert!(ty.matches(&Value::Bool(true)));
        assert!(ty.matches(&Value::Map(std::collections::HashMap::from([(
            "skip".to_string(),
            Value::Bool(true)
        )]))));
        assert!(!ty.matches(&Value::Int(3)));
    }

    /// The size of a whole number decides whether it is an `Int` or a `Uint`, not its
    /// author. So `int` takes both, and `uint` takes every number that is not negative.
    #[test]
    fn a_whole_number_matches_whichever_variant_holds_it() {
        for (ty, v, want) in [
            (ParamType::Int, Value::Int(-1), true),
            (ParamType::Int, Value::Uint(u64::MAX), true),
            (ParamType::Uint, Value::Uint(u64::MAX), true),
            (ParamType::Uint, Value::Int(5), true),
            (ParamType::Uint, Value::Int(-1), false),
            (ParamType::Int, Value::Float(3.0), false),
        ] {
            assert_eq!(ty.matches(&v), want, "{ty:?} {v:?}");
        }
        assert_eq!(
            ParamType::String.describe_mismatch(&Value::Uint(u64::MAX)),
            "int"
        );
    }

    #[test]
    fn a_union_of_literals_renders_quoted_and_matches_only_its_literals() {
        let ty = ParamType::one_of(["caller", "tree_root"]);
        assert_eq!(ty.render(), r#""caller" | "tree_root""#);
        assert!(ty.matches(&Value::String("tree_root".to_string())));
        // A similar string, a prefix and the empty string are all refused.
        for bad in ["root", "tree_roo", "tree_root_", "", "Caller"] {
            assert!(!ty.matches(&Value::String(bad.to_string())), "{bad}");
        }
        assert!(!ty.matches(&Value::Bool(true)));

        // Inside another union, the literals become direct members of it. They and
        // the other members all render and match.
        let u = ParamType::union(vec![ParamType::Bool, ty.clone()]);
        assert_eq!(
            u,
            ParamType::Union(vec![
                ParamType::Bool,
                ParamType::literal("caller"),
                ParamType::literal("tree_root"),
            ])
        );
        assert_eq!(u.render(), r#"bool | "caller" | "tree_root""#);
        assert!(u.matches(&Value::Bool(false)));
        assert!(u.matches(&Value::String("caller".to_string())));
        assert_eq!(u.literals(), ["caller", "tree_root"]);
        // A list of literals accepts no literal as the value itself.
        assert!(ParamType::list(ty).literals().is_empty());
        assert!(ParamType::String.literals().is_empty());
    }

    /// A set of one is just its literal, and the empty string is a literal
    /// like any other.
    #[test]
    fn a_single_literal_is_not_wrapped_in_a_union() {
        assert_eq!(ParamType::one_of(["only"]), ParamType::literal("only"));
        let ty = ParamType::literal("");
        assert_eq!(ty.render(), r#""""#);
        assert!(ty.matches(&Value::String(String::new())));
        assert!(!ty.matches(&Value::String(" ".to_string())));
        assert_eq!(ty.literals(), [""]);
        // A literal that several members have is listed once.
        let dup = ParamType::Union(vec![ParamType::literal("a"), ParamType::one_of(["a", "b"])]);
        assert_eq!(dup.literals(), ["a", "b"]);
    }

    #[test]
    fn a_wrong_literal_names_the_string_it_got() {
        let sig = FnSignature {
            positional: vec![],
            named: vec![Param::required("mode", ParamType::one_of(["a", "b"]))],
            variadic: None,
            returns: ParamType::Null,
        };
        let err = sig
            .validate_args(
                "f",
                vec![],
                HashMap::from([("mode".to_string(), Value::String("c".to_string()))]),
            )
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            r#"f: argument `mode` expected "a" | "b", got "c""#
        );
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// The message for a container names the first entry that does not match, in
    /// sorted key order, also inside a union, a struct, a map or a list.
    #[test]
    fn a_container_mismatch_names_the_offending_path_and_value() {
        let presenter = ParamType::one_of(["cloud", "registry.config"]);
        let present = ParamType::strukt(vec![
            ("env", ParamType::map(ParamType::String)),
            (
                "helper",
                ParamType::union(vec![
                    presenter.clone(),
                    ParamType::strukt(vec![("presenter", presenter)]),
                ]),
            ),
        ]);
        let v = map(&[("helper", s("cluster"))]);
        assert_eq!(
            present.describe_mismatch(&v),
            r#"map (`helper`: "cluster")"#
        );
        // Into the union's struct member, then its literal field.
        let v = map(&[("helper", map(&[("presenter", s("secrets"))]))]);
        assert_eq!(
            present.describe_mismatch(&v),
            r#"map (`helper.presenter`: "secrets")"#
        );
        // Two mismatches: the first in sorted order is named. Then an unknown key.
        let v = map(&[("zzz", s("x")), ("env", map(&[("B", Value::Int(1))]))]);
        assert_eq!(present.describe_mismatch(&v), "map (`env.B`: int)");
        let v = map(&[("bogus", s("x"))]);
        assert_eq!(
            present.describe_mismatch(&v),
            "map (`bogus`: unknown field)"
        );
        // A list index, and a map of lists.
        let ty = ParamType::map(ParamType::list(ParamType::String));
        let v = map(&[("a", Value::List(vec![s("ok"), Value::Bool(true)]))]);
        assert_eq!(ty.describe_mismatch(&v), "map (`a[1]`: bool)");
        // The container itself has the wrong shape, so only its kind is named.
        assert_eq!(ParamType::String.describe_mismatch(&map(&[])), "map");
        // Two union members have the container's shape, so no entry is named.
        let ambiguous = ParamType::union(vec![
            ParamType::map(ParamType::Bool),
            ParamType::map(ParamType::Int),
        ]);
        assert_eq!(ambiguous.describe_mismatch(&map(&[("a", s("x"))])), "map");
        // A scalar is named by its kind.
        assert_eq!(ParamType::String.describe_mismatch(&Value::Int(1)), "int");
    }

    /// In a union of structs, a literal field is the tag of each member. When a dict
    /// has the tag of one member, the message names the mismatch inside that member.
    /// Without a tag, or with one that no member has, it names no entry.
    #[test]
    fn a_tagged_union_names_the_mismatch_inside_the_member_the_tag_picks() {
        let ty = ParamType::union(vec![
            ParamType::one_of(["one", "two"]),
            ParamType::strukt(vec![
                ("kind", ParamType::literal("one")),
                ("hosts", ParamType::list(ParamType::String)),
            ]),
            ParamType::strukt(vec![
                ("kind", ParamType::literal("two")),
                ("user", ParamType::String),
            ]),
        ]);
        let ok = map(&[("kind", s("two")), ("user", s("u"))]);
        assert!(ty.matches(&ok));
        let unknown = map(&[("kind", s("two")), ("hosts", s("h"))]);
        assert!(!ty.matches(&unknown));
        assert_eq!(
            ty.describe_mismatch(&unknown),
            "map (`hosts`: unknown field)"
        );
        let wrong = map(&[("kind", s("one")), ("hosts", s("h"))]);
        assert_eq!(ty.describe_mismatch(&wrong), "map (`hosts`: string)");
        for untagged in [
            map(&[("hosts", s("h"))]),
            map(&[("kind", s("three")), ("hosts", s("h"))]),
            map(&[("kind", Value::Int(1))]),
        ] {
            assert_eq!(ty.describe_mismatch(&untagged), "map", "{untagged:?}");
        }

        // The tag also decides beside a member that takes any dict of strings. Only the
        // member that a dict names checks it. A dict that names none can match the
        // other member.
        let open = ParamType::union(vec![ty, ParamType::map(ParamType::String)]);
        assert!(open.matches(&ok));
        assert!(!open.matches(&unknown));
        assert_eq!(
            open.describe_mismatch(&unknown),
            "map (`hosts`: unknown field)"
        );
        assert!(open.matches(&map(&[("kind", s("three")), ("any", s("x"))])));
        assert!(open.matches(&map(&[("any", s("x"))])));
    }

    /// `any` takes every value that the other members of its union refuse, with one
    /// exception. A dict that names a member by its tag is checked only by that member,
    /// so a typo in it is still an error.
    #[test]
    fn any_in_a_union_takes_all_but_a_mistake_in_a_tagged_member() {
        let ty = ParamType::union(vec![
            ParamType::strukt(vec![
                ("kind", ParamType::literal("one")),
                ("host", ParamType::String),
            ]),
            ParamType::Any,
        ]);
        for v in [
            Value::Null(),
            Value::Bool(true),
            s("x"),
            Value::List(vec![s("x"), Value::Bool(false)]),
            map(&[("kind", s("two"))]),
            map(&[("kind", s("one")), ("host", s("h"))]),
        ] {
            assert!(ty.matches(&v), "{v:?}");
        }
        assert!(!ty.matches(&map(&[("kind", s("one")), ("hots", s("h"))])));
    }

    /// A named type acts as its fallback until it is resolved. Resolving replaces it, at
    /// any depth, by its definition, or by its fallback when it has none. When the
    /// definition is a union inside another union, its members join the outer one.
    #[test]
    fn a_named_type_is_its_fallback_until_resolved() {
        let loose = ParamType::union(vec![ParamType::String, ParamType::map(ParamType::String)]);
        let named = ParamType::named("t", loose.clone());
        assert_eq!(named.render(), loose.render());
        let dict = map(&[("any", s("x"))]);
        assert!(named.matches(&dict));
        assert!(!named.matches(&Value::Int(1)));
        assert!(named.has_named());

        let strict = ParamType::union(vec![
            ParamType::literal("a"),
            ParamType::strukt(vec![("only", ParamType::String)]),
        ]);
        let mut ty = ParamType::strukt(vec![
            ("x", named.clone()),
            (
                "y",
                ParamType::list(ParamType::named("other", ParamType::Int)),
            ),
            ("z", ParamType::union(vec![ParamType::Null, named.clone()])),
        ]);
        let mut sig = FnSignature {
            positional: vec![Param::required("p", named.clone())],
            named: vec![],
            variadic: None,
            returns: ty.clone(),
        };
        let define = |n: &str| (n == "t").then(|| strict.clone());
        ty.resolve_named(&define);
        sig.resolve_named(&define);
        assert!(!ty.has_named() && !sig.has_named());
        let expected = ParamType::strukt(vec![
            ("x", strict.clone()),
            ("y", ParamType::list(ParamType::Int)),
            (
                "z",
                ParamType::union(vec![
                    ParamType::Null,
                    ParamType::literal("a"),
                    ParamType::strukt(vec![("only", ParamType::String)]),
                ]),
            ),
        ]);
        assert_eq!(ty, expected);
        assert_eq!(sig.returns, expected);
        assert_eq!(sig.positional[0].ty, strict);
        assert!(!strict.matches(&dict));
    }

    /// A quoted user string is cut at 64 characters, not at 64 bytes.
    #[test]
    fn a_quoted_mismatch_is_capped() {
        let ty = ParamType::literal("a");
        let exact = "é".repeat(64);
        assert_eq!(ty.describe_mismatch(&s(&exact)), format!("{exact:?}"));
        let long = "é".repeat(65);
        assert_eq!(ty.describe_mismatch(&s(&long)), format!("\"{exact}…\""));
        // A key on the path is capped too.
        let key = "k".repeat(70);
        let v = map(&[(key.as_str(), s("x"))]);
        assert_eq!(
            ParamType::map(ty).describe_mismatch(&v),
            format!("map (`{}…`: \"x\")", "k".repeat(64))
        );
    }

    #[test]
    fn struct_renders_fields_in_order() {
        let ty = ParamType::strukt(vec![
            ("env", ParamType::map(ParamType::String)),
            ("pass_env", ParamType::list(ParamType::String)),
        ]);
        assert_eq!(
            ty.render(),
            "struct(env: map[string], pass_env: list[string])"
        );
    }

    #[test]
    fn struct_matches_subset_of_known_fields_and_rejects_unknown() {
        use std::collections::HashMap;
        let ty = ParamType::strukt(vec![
            ("env", ParamType::map(ParamType::String)),
            ("pass_env", ParamType::list(ParamType::String)),
        ]);
        // Fields are optional, so an empty map and a subset both match.
        assert!(ty.matches(&Value::Map(HashMap::new())));
        assert!(ty.matches(&Value::Map(HashMap::from([(
            "pass_env".to_string(),
            Value::List(vec![Value::String("HOME".to_string())])
        )]))));
        // A known field with a value of the wrong type fails.
        assert!(!ty.matches(&Value::Map(HashMap::from([(
            "env".to_string(),
            Value::Bool(true)
        )]))));
        // An unknown key fails.
        assert!(!ty.matches(&Value::Map(HashMap::from([(
            "nope".to_string(),
            Value::String("x".to_string())
        )]))));
    }

    #[test]
    fn bool_or_struct_union_accepts_both_forms() {
        use std::collections::HashMap;
        let ty = ParamType::union(vec![
            ParamType::Bool,
            ParamType::strukt(vec![("env", ParamType::map(ParamType::String))]),
        ]);
        assert!(ty.matches(&Value::Bool(false)));
        assert!(ty.matches(&Value::Map(HashMap::from([(
            "env".to_string(),
            Value::Map(HashMap::from([(
                "K".to_string(),
                Value::String("v".to_string())
            )]))
        )]))));
    }

    #[test]
    fn missing_required_positional_errors() {
        let err = sig_one_string()
            .validate_args("fs.glob", vec![], HashMap::new())
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("fs.glob"), "{msg}");
        assert!(msg.contains("pattern"), "{msg}");
    }

    #[test]
    fn wrong_positional_type_errors() {
        let err = sig_one_string()
            .validate_args("fs.glob", vec![Value::Int(7)], HashMap::new())
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("expected string"), "{msg}");
        assert!(msg.contains("got int"), "{msg}");
    }

    #[test]
    fn too_many_positional_errors() {
        let err = sig_one_string()
            .validate_args(
                "fs.glob",
                vec![Value::String("a".into()), Value::String("b".into())],
                HashMap::new(),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("at most 1 positional"),
            "{err:#}"
        );
    }

    #[test]
    fn unknown_named_errors() {
        let mut named = HashMap::new();
        named.insert("bogus".to_string(), Value::Int(1));
        let err = sig_one_string()
            .validate_args("fs.glob", vec![Value::String("a".into())], named)
            .unwrap_err();
        assert!(format!("{err:#}").contains("bogus"), "{err:#}");
    }

    #[test]
    fn missing_required_named_errors() {
        let sig = FnSignature {
            positional: vec![],
            named: vec![Param::required("provider", ParamType::String)],
            variadic: None,
            returns: ParamType::Null,
        };
        let err = sig.validate_args("ps", vec![], HashMap::new()).unwrap_err();
        assert!(format!("{err:#}").contains("provider"), "{err:#}");
    }

    #[test]
    fn optional_named_default_substituted() {
        let sig = FnSignature {
            positional: vec![],
            named: vec![Param::optional("abs", ParamType::Bool, Value::Bool(false))],
            variadic: None,
            returns: ParamType::Null,
        };
        let (_, named) = sig.validate_args("f", vec![], HashMap::new()).unwrap();
        assert_eq!(named.get("abs"), Some(&Value::Bool(false)));
    }

    /// Each `HashMap` iterates in its own order. If that order decided the text of the
    /// error, a few rounds would show it.
    #[test]
    fn every_unknown_named_argument_is_named_in_a_fixed_order() {
        let sig = sig_one_string();
        let error_for = |names: &[&str]| {
            let named = names
                .iter()
                .map(|n| (n.to_string(), Value::Int(1)))
                .collect();
            let err = sig
                .validate_args("f", vec![Value::String("a".into())], named)
                .unwrap_err();
            format!("{err:#}")
        };
        for _ in 0..50 {
            assert_eq!(
                error_for(&["zeta", "alpha", "mid"]),
                "f: unknown keyword arguments `alpha`, `mid`, `zeta`"
            );
        }
        assert_eq!(error_for(&["zeta"]), "f: unknown keyword argument `zeta`");
    }

    #[test]
    fn list_element_type_checked() {
        let sig = FnSignature {
            positional: vec![Param::required("elems", ParamType::list(ParamType::String))],
            named: vec![],
            variadic: None,
            returns: ParamType::String,
        };
        // A list with mixed types is refused.
        let bad = sig
            .validate_args(
                "fs.join",
                vec![Value::List(vec![Value::String("a".into()), Value::Int(1)])],
                HashMap::new(),
            )
            .unwrap_err();
        assert!(
            format!("{bad:#}").contains("expected list[string]"),
            "{bad:#}"
        );
        // A list with one type is accepted.
        assert!(
            sig.validate_args(
                "fs.join",
                vec![Value::List(vec![Value::String("a".into())])],
                HashMap::new(),
            )
            .is_ok()
        );
    }

    #[test]
    fn variadic_collects_surplus_positionals() {
        let sig = FnSignature {
            positional: vec![],
            named: vec![],
            variadic: Some(Param::required("elems", ParamType::String)),
            returns: ParamType::String,
        };
        // Any number of positional arguments is accepted, and each is passed on alone.
        let (pos, _) = sig
            .validate_args(
                "fs.join",
                vec![
                    Value::String("a".into()),
                    Value::String("b".into()),
                    Value::String("c".into()),
                ],
                HashMap::new(),
            )
            .unwrap();
        assert_eq!(pos.len(), 3);
        // No positional argument is fine.
        assert!(sig.validate_args("fs.join", vec![], HashMap::new()).is_ok());
        // Each variadic element is type-checked.
        let err = sig
            .validate_args("fs.join", vec![Value::Int(1)], HashMap::new())
            .unwrap_err();
        assert!(format!("{err:#}").contains("expected string"), "{err:#}");
    }

    #[test]
    fn variadic_renders_with_star() {
        let sig = FnSignature {
            positional: vec![],
            named: vec![],
            variadic: Some(Param::required("elems", ParamType::String)),
            returns: ParamType::String,
        };
        assert_eq!(sig.render("join"), "join(*elems: string) -> string");
    }

    #[test]
    fn validate_return_checks_type() {
        let sig = sig_one_string();
        assert!(
            sig.validate_return("fs.glob", &Value::List(vec![Value::String("a".into())]))
                .is_ok()
        );
        let err = sig
            .validate_return("fs.glob", &Value::String("oops".into()))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("return value expected list[string]"),
            "{err:#}"
        );
    }

    #[test]
    fn render_reads_well() {
        assert_eq!(
            sig_one_string().render("glob"),
            "glob(pattern: string) -> list[string]"
        );
    }

    #[test]
    fn optional_params_render_with_question_mark() {
        // Only a parameter with a default gets a trailing `?`. A required one does not,
        // and a variadic stays `*name`.
        let sig = FnSignature {
            positional: vec![
                Param::required("src", ParamType::String),
                Param::optional("abs", ParamType::Bool, Value::Bool(false)),
            ],
            named: vec![Param::optional(
                "sep",
                ParamType::String,
                Value::String("/".into()),
            )],
            variadic: None,
            returns: ParamType::String,
        };
        assert_eq!(
            sig.render("join"),
            "join(src: string, abs?: bool, sep?: string) -> string"
        );
    }
}
