//! Runtime support for the spec derives (`Spec`, `SpecStruct`, `SpecEnum`,
//! `SpecUnion`).
//!
//! A target config spec is a struct whose fields are parsed out of the raw
//! config map a provider reports (`HashMap<String, Value>`; e.g. a `target()`
//! call in the buildfile provider's BUILD file). [`FromSpecValue`] is the
//! single source of truth pairing *how a field parses* with *what shape it
//! accepts* (its [`ParamType`]); the derive reads both off the field type so
//! the parser and the LSP schema cannot drift.
//!
//! Field/value types implement [`FromSpecValue`] in one of four ways:
//!   * the primitive and container impls below (`String`, `bool`, `u32`,
//!     `NonZeroU64`, `Vec<String>`, the two `HashMap` shapes). Several are
//!     themselves unions (e.g. `string | list[string]`) and reuse
//!     `hcore::htvalue::parse_*`;
//!   * `#[derive(SpecStruct)]`: a nested object with well-known keys
//!     (`map[...]`);
//!   * `#[derive(SpecEnum)]`: a string-valued enum;
//!   * `#[derive(SpecUnion)]`: a value accepting one of several shapes; or a
//!     hand-written impl for any other shape (see [`TargetSpecCache`], the
//!     shared `cache` attribute).

use anyhow::Context as _;
use hcore::htvalue::signature::ParamType;
use hcore::htvalue::{
    Value, parse_bool, parse_map_string_map_string_strings, parse_map_string_string,
    parse_map_string_strings, parse_string, parse_strings, quote_str,
};

pub use htspec_derive::{Spec, SpecEnum, SpecStruct, SpecUnion};

mod cache;
pub use cache::{KEY_ON_INPUTS, KEY_ON_OUTPUT, TargetSpecCache, parse_cache_history};

// The `Spec` derive macro emits `crate::htspec::DriverField` / `DriverSchema`.
// Re-export them here so that those expansions resolve in this crate and in
// every crate that re-exports `htspec` at its root.
pub use crate::driver::{DriverField, DriverSchema};

/// Context the `Spec` derive puts on a field's parse error: which option of
/// the spec's config failed, so a diagnostic can point at it.
/// Displays as ``parse `key` ``.
#[derive(Debug, Clone, Copy)]
pub struct OptionContext {
    pub key: &'static str,
}

impl std::fmt::Display for OptionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "parse `{}`", self.key)
    }
}

impl std::error::Error for OptionContext {}

/// The error the `Spec` derive gives a config holding options it does not
/// know (`keys`, sorted), with the options it does (`known`, in field order)
/// so the error can suggest the nearest.
///
/// Its text carries the suggestion and the valid options inline, as
/// `unknown option `dep`; did you mean `deps`? (valid options: deps, out)`,
/// because this error of a cdylib driver reaches heph as text only. A host that
/// holds the type builds a [`Diagnostic`](hcore::diagnostic::Diagnostic) from
/// [`UnknownOptions::message`] and [`UnknownOptions::hints`] instead.
#[derive(Debug, Clone)]
pub struct UnknownOptions {
    pub keys: Vec<String>,
    pub known: &'static [&'static str],
}

/// The most valid options an unknown-option error lists.
const VALID_OPTIONS_SHOWN: usize = 10;

impl UnknownOptions {
    /// "unknown option `dep`", or "unknown options `a`, `b`" for several.
    pub fn message(&self) -> String {
        let quoted: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("`{}`", hcore::diagnostic::escape_control(k)))
            .collect();
        match quoted.as_slice() {
            [one] => format!("unknown option {one}"),
            many => format!("unknown options {}", many.join(", ")),
        }
    }

    /// Each unknown key with its nearest known options, in key order; a key
    /// with none is left out.
    fn near_misses(&self) -> impl Iterator<Item = (&str, Vec<&'static str>)> {
        self.keys.iter().filter_map(|k| {
            let names = hcore::suggest::suggest(k, self.known.iter().copied());
            (!names.is_empty()).then_some((k.as_str(), names))
        })
    }

    /// What to do about it: for one unknown key, one
    /// [`DidYouMean`](hcore::diagnostic::HintKind::DidYouMean) hint per near
    /// name; for several, one sentence per key that has any (a bare name
    /// would not say which key it replaces). Then the valid options.
    pub fn hints(&self) -> Vec<hcore::diagnostic::Hint> {
        use hcore::diagnostic::{Hint, HintKind, escape_control};
        let mut hints = Vec::new();
        for (key, names) in self.near_misses() {
            if self.keys.len() == 1 {
                hints.extend(hcore::suggest::did_you_mean(&names));
            } else if let Some(text) = hcore::suggest::did_you_mean_text(&names) {
                hints.push(Hint::new(
                    HintKind::Other,
                    format!("for `{}`, {text}", escape_control(key)),
                ));
            }
        }
        hints.push(Hint::new(HintKind::ValidValues, self.valid_options()));
        hints
    }

    /// "valid options: a, b, …", or that there are none.
    fn valid_options(&self) -> String {
        if self.known.is_empty() {
            return "it takes no options".to_owned();
        }
        format!(
            "valid options: {}",
            hcore::suggest::listed(self.known.iter().copied(), VALID_OPTIONS_SHOWN)
        )
    }
}

impl std::fmt::Display for UnknownOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())?;
        for (key, names) in self.near_misses() {
            let Some(text) = hcore::suggest::did_you_mean_text(&names) else {
                continue;
            };
            if self.keys.len() == 1 {
                write!(f, "; {text}")?;
            } else {
                write!(
                    f,
                    "; for `{}`, {text}",
                    hcore::diagnostic::escape_control(key)
                )?;
            }
        }
        write!(f, " ({})", self.valid_options())
    }
}

impl std::error::Error for UnknownOptions {}

/// The option a spec error is about, outermost first: the option whose
/// parse failed, or the first unknown one. `None` for any other error.
pub fn error_option(e: &anyhow::Error) -> Option<&str> {
    if let Some(c) = hcore::hmemoizer::downcast_chain_ref::<OptionContext>(e) {
        return Some(c.key);
    }
    hcore::hmemoizer::downcast_chain_ref::<UnknownOptions>(e)?
        .keys
        .first()
        .map(String::as_str)
}

/// What a `#[derive(Spec)]` struct knows about its own fields, for code that
/// must name them as `'static` strings: a function signature's
/// [`Param`](hcore::htvalue::signature::Param) borrows its name for
/// `'static`, while a [`DriverField`] owns its name.
/// Implemented by the derive; see `hplugin::function::spec_params`.
pub trait SpecFields {
    /// Each field's key, in field order: the literals the derive read them
    /// from, so `KEYS[i]` is the name of `schema().fields[i]`.
    const KEYS: &'static [&'static str];

    /// The struct's schema, as its inherent `schema()`.
    fn schema() -> DriverSchema;
}

/// A type parsable from a spec's config [`Value`] that also describes its own
/// accepted shape. Implemented for the primitive and container shapes specs use;
/// implement it by hand (or via `#[derive(SpecUnion)]`) for other union types.
pub trait FromSpecValue: Sized {
    /// Parse a present config value into this type.
    fn from_spec_value(v: &Value) -> anyhow::Result<Self>;

    /// The shape this type accepts, for the LSP schema.
    fn spec_param_type() -> ParamType;
}

/// The type of a `#[derive(SpecStruct)]` struct that names its keys, so the
/// editor flags an unknown one. Implemented by the derive.
///
/// For a provider state's schema. A driver's schema keeps
/// [`FromSpecValue::spec_param_type`]: the kwargs types of every driver are in
/// the key of each package's `build-lint-check`, and a struct there is typed
/// as a dict of anything, so using this one would move those keys and make
/// that check weaker. A type that already was a struct may use it.
///
/// Building the type gives null to the parser of each field without an
/// explicit `ty`.
pub trait KeyedType {
    fn keyed_param_type() -> ParamType;
}

/// The type of one field in [`KeyedType::keyed_param_type`]: `ty`, and null too
/// when `parse` takes it. A `bool` or a list reads `None` as "not set", which
/// its own type does not say.
///
/// Called by the derive.
#[doc(hidden)]
pub fn keyed_field_type<T>(
    ty: ParamType,
    parse: impl Fn(&Value) -> anyhow::Result<T>,
) -> ParamType {
    if ty.matches(&Value::Null()) || parse(&Value::Null()).is_err() {
        ty
    } else {
        ParamType::union(vec![ty, ParamType::Null])
    }
}

/// Reject a value that carries a deferred reference in a field that cannot take
/// one.
///
/// The shared decoders of the string types call this, so a driver needs no
/// per-field annotation. A reference in `out`, `deps`, `name`, a glob or an
/// address filter is a parse error in every driver. Only
/// [`Deferred`](crate::driver::Deferred) accepts one.
///
/// If a driver changes a field from `Deferred<String>` to `String`, a spec
/// containing a reference (e.g. in the buildfile provider's BUILD file) fails
/// with an error. Without this check the field would silently use the literal.
///
/// Only the kinds heph **resolves** are reserved
/// ([`DEFERRED_KINDS`](hcore::template::DEFERRED_KINDS)): `read`, `runtime_read`,
/// `src`, `resource` and `endpoint`. An ordinary field must still accept
/// `${FOO:-default}`, `${OUT}`, `${src:0:3}` (bash substring expansion),
/// `${env:FOO}` (several tools' own template syntax) and `sed 's/${/X/'`. heph
/// expands none of them, and refusing them would break specs (e.g. BUILD files)
/// that do not use deferred values.
pub fn reject_deferred_reference(s: &str) -> anyhow::Result<()> {
    let Some(r) = hcore::template::first_deferred_ref(s) else {
        return Ok(());
    };
    anyhow::bail!(
        "`{}` is a deferred value reference, and this field does not accept one. A reference may \
         only appear in a field a driver has typed as accepting it — everything that decides \
         graph shape or identity (`deps`, `tools`, `runner`, `out`, `name`, a glob, an address \
         filter) is deliberately not one",
        r.raw
    )
}

/// [`reject_deferred_reference`] for a value a hand-written decoder matches
/// on: a string in which heph found a reference arrives as
/// [`Value::Template`], and a match on `Value::String` alone would call it a
/// value of the wrong type.
pub fn reject_deferred_value(v: &Value) -> anyhow::Result<()> {
    match v {
        Value::String(s) => reject_deferred_reference(s),
        Value::Template(t) => reject_deferred_reference(t.text()),
        _ => Ok(()),
    }
}

impl FromSpecValue for String {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let s = parse_string(v)?
            .ok_or_else(|| anyhow::anyhow!("invalid: expected string, got null"))?;
        reject_deferred_reference(&s)?;
        Ok(s)
    }

    fn spec_param_type() -> ParamType {
        ParamType::String
    }
}

/// The shared `resources` attribute: a `{pool: amount}` dict, parsed by the one
/// SDK parser ([`Resources::from_value`](crate::driver::Resources::from_value)).
/// A driver config carries it as a `resources: Resources` field and moves it
/// onto [`TargetDef::resources`](crate::driver::targetdef::TargetDef::resources);
/// it must never reach a def hash.
impl FromSpecValue for crate::driver::Resources {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        Self::from_value(v)
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![
            ParamType::map(ParamType::union(vec![
                ParamType::Int,
                ParamType::Float,
                ParamType::String,
            ])),
            ParamType::Null,
        ])
    }
}

/// The shared `timeout` attribute, parsed by the one SDK parser
/// ([`Timeout::from_value`](crate::driver::Timeout::from_value)). A driver
/// config carries it as a `timeout: Option<Timeout>` field and moves it onto
/// [`TargetDef::timeout`](crate::driver::targetdef::TargetDef::timeout); the
/// engine enforces it, and it must never reach a def hash.
impl FromSpecValue for crate::driver::Timeout {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        reject_deferred_value(v)?;
        Self::from_value(v)
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::Int])
    }
}

/// The `cache.max_age_local` value, parsed by the one SDK parser
/// ([`MaxAgeLocal::from_value`](crate::driver::MaxAgeLocal::from_value)). The
/// engine measures it; it must never reach a def hash.
impl FromSpecValue for crate::driver::MaxAgeLocal {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        reject_deferred_value(v)?;
        Self::from_value(v)
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::Int])
    }
}

/// Any decodable type can be optional: absent or null is `None`.
///
/// This is one blanket impl rather than one per `Option<T>`, so a nested config
/// struct can have an optional field with no code for it in the leaf type.
impl<T: FromSpecValue> FromSpecValue for Option<T> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        // `T::from_spec_value` applies the checks of `T` (for `String`, the
        // refusal of a deferred reference), so an optional field follows the
        // same rule as a required one.
        match v {
            Value::Null() => Ok(None),
            other => Ok(Some(T::from_spec_value(other)?)),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![T::spec_param_type(), ParamType::Null])
    }
}

/// A `{name: value}` map that keeps its keys in order.
///
/// Strict where [`HashMap<String, String>`] is lenient: a bare string does not
/// become `{"": s}`. The ordered form is for a map in which an entry without a
/// name has no meaning, such as the `env` of a credential presentation.
impl FromSpecValue for std::collections::BTreeMap<String, String> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        ordered_map(v, "{string: string}", String::from_spec_value)
    }

    fn spec_param_type() -> ParamType {
        ParamType::map(ParamType::String)
    }
}

/// The same map, whose **values** may carry a deferred reference.
///
/// The type parameter alone makes a field deferrable. heph substitutes in a
/// credential's `present.env`, which has this type. It does not in the
/// credential's `audience`, where the text would reach the tool verbatim.
impl FromSpecValue for std::collections::BTreeMap<String, crate::driver::Deferred<String>> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        ordered_map(
            v,
            "{string: string}",
            crate::driver::Deferred::<String>::from_spec_value,
        )
    }

    fn spec_param_type() -> ParamType {
        ParamType::map(ParamType::String)
    }
}

/// A `{name: [string]}` map, keys required and order kept.
///
/// Strict where [`HashMap<String, Vec<String>>`] is lenient about the *map*: a
/// bare string or list does not become `{"": …}`, because the key has a meaning
/// (a platform, for example) that has no default. Each *value* takes
/// either shape, as every list field does, and the type names both.
impl FromSpecValue for std::collections::BTreeMap<String, Vec<String>> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        ordered_map(
            v,
            "{string: string | [string]}",
            Vec::<String>::from_spec_value,
        )
    }

    fn spec_param_type() -> ParamType {
        ParamType::map(Vec::<String>::spec_param_type())
    }
}

/// A `{string: T}` map, keys checked and order preserved. `expected` is the
/// shape the error names when `v` is not a map.
///
/// Keys are never templates in any driver. The host's walk does not recurse
/// into them, so a reference there would never be substituted and would become a
/// variable literally named `${read://a:b}`. This function refuses it for every
/// driver.
///
/// Public for a field that is a map of structs, which has no [`FromSpecValue`]
/// of its own: call this from the field's `#[spec(parse = …)]`.
pub fn ordered_map<T>(
    v: &Value,
    expected: &str,
    value: impl Fn(&Value) -> anyhow::Result<T>,
) -> anyhow::Result<std::collections::BTreeMap<String, T>> {
    match v {
        Value::Map(m) => m
            .iter()
            .map(|(k, v)| {
                reject_deferred_reference(k)?;
                let parsed = value(v).with_context(|| format!("key {}", quote_str(k)))?;
                Ok((k.clone(), parsed))
            })
            .collect(),
        other => anyhow::bail!("invalid: expected {expected}, got: {}", other.render()),
    }
}

/// The one field type that accepts a deferred reference.
///
/// `spec_param_type` is [`ParamType::String`] on purpose: to a spec's author
/// (e.g. a BUILD file's) and to a language server this *is* a string field. It
/// accepts every string that a `String` field accepts, and a reference too.
impl FromSpecValue for crate::driver::Deferred<String> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let s = parse_string(v)?
            .ok_or_else(|| anyhow::anyhow!("invalid: expected string, got null"))?;
        Ok(crate::driver::Deferred::new(s))
    }

    fn spec_param_type() -> ParamType {
        ParamType::String
    }
}

/// The list form of a field that accepts references, so nothing is refused.
impl FromSpecValue for Vec<crate::driver::Deferred<String>> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        Ok(parse_strings(v)?
            .into_iter()
            .map(crate::driver::Deferred::new)
            .collect())
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)])
    }
}

impl FromSpecValue for bool {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        parse_bool(v)
    }

    fn spec_param_type() -> ParamType {
        ParamType::Bool
    }
}

impl FromSpecValue for u32 {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let n = match v {
            Value::Int(i) => i128::from(*i),
            Value::Uint(u) => i128::from(*u),
            _ => anyhow::bail!("invalid: expected int, got: {}", v.render()),
        };
        // The message names no `u32`: a spec's author does not know that type.
        u32::try_from(n).map_err(|_e| {
            anyhow::anyhow!(
                "invalid: expected a non-negative integer of at most {}, got: {n}",
                u32::MAX
            )
        })
    }

    fn spec_param_type() -> ParamType {
        ParamType::Int
    }
}

/// A count that must be at least one (a size or entry limit).
impl FromSpecValue for std::num::NonZeroU64 {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let n = match v {
            Value::Uint(u) => i128::from(*u),
            Value::Int(i) => i128::from(*i),
            _ => anyhow::bail!("invalid: expected int, got: {}", v.render()),
        };
        u64::try_from(n)
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| anyhow::anyhow!("invalid: expected a positive integer, got: {n}"))
    }

    fn spec_param_type() -> ParamType {
        ParamType::Int
    }
}

impl FromSpecValue for Vec<String> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let out = parse_strings(v)?;
        for s in &out {
            reject_deferred_reference(s)?;
        }
        Ok(out)
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)])
    }
}

impl FromSpecValue for std::collections::HashMap<String, Vec<String>> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let out = parse_map_string_strings(v)?;
        // Keys as well as values: a dep group or an environment variable
        // *named* `${read://a:b}` is a typo, and the host's walk does not recurse
        // into keys, so nothing would ever resolve it.
        for s in out.keys().chain(out.values().flatten()) {
            reject_deferred_reference(s)?;
        }
        Ok(out)
    }

    fn spec_param_type() -> ParamType {
        let str_or_list =
            ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)]);
        ParamType::union(vec![
            ParamType::String,
            ParamType::list(ParamType::String),
            ParamType::map(str_or_list),
        ])
    }
}

impl FromSpecValue
    for std::collections::HashMap<String, std::collections::HashMap<String, Vec<String>>>
{
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let out = parse_map_string_map_string_strings(v)?;
        for (k, inner) in &out {
            reject_deferred_reference(k)?;
            for s in inner.keys().chain(inner.values().flatten()) {
                reject_deferred_reference(s)?;
            }
        }
        Ok(out)
    }

    fn spec_param_type() -> ParamType {
        let str_or_list =
            ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)]);
        ParamType::map(ParamType::map(str_or_list))
    }
}

impl FromSpecValue for std::collections::HashMap<String, String> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let out = parse_map_string_string(v)?;
        for s in out.keys().chain(out.values()) {
            reject_deferred_reference(s)?;
        }
        Ok(out)
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::map(ParamType::String)])
    }
}

/// An environment: `{NAME: value}`, whose **values** may carry a deferred
/// reference.
///
/// Strict where [`HashMap<String, String>`] is lenient: a bare string does not
/// become `{"": s}`. An env entry is a variable and needs a name; otherwise
/// `env = "X"` would silently set nothing. `None` is no environment.
///
/// Keys stay reserved: the host's walk does not recurse into them, so a
/// reference there would never be substituted and would name a variable
/// literally `${read://a:b}`.
impl FromSpecValue for std::collections::HashMap<String, crate::driver::Deferred<String>> {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        if let Value::String(_) | Value::Template(_) = v {
            anyhow::bail!(
                "invalid: expected {{string: string}} (NAME: value), got: {}; a variable needs a name, as in {{\"NAME\": {}}}",
                v.render(),
                v.render()
            );
        }
        parse_map_string_string(v)?
            .into_iter()
            .map(|(k, v)| {
                reject_deferred_reference(&k)?;
                Ok((k, crate::driver::Deferred::new(v)))
            })
            .collect()
    }

    fn spec_param_type() -> ParamType {
        ParamType::map(ParamType::String)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::DriverField;
    use std::collections::HashMap;

    // A spec exercising the common field shapes plus every per-field override.
    /// doc on run
    #[derive(Spec, Debug, PartialEq)]
    struct DemoSpec {
        /// Command to run.
        run: Vec<String>,
        deps: HashMap<String, Vec<String>>,
        env: HashMap<String, String>,
        #[spec(rename = "out")]
        outputs: HashMap<String, Vec<String>>,
        #[spec(default = 1u32, parse = parse_count, ty = ParamType::Int)]
        count: u32,
        #[spec(with = mode_spec)]
        mode: Mode,
    }

    #[derive(Debug, PartialEq, Default)]
    enum Mode {
        #[default]
        Off,
        On,
    }

    fn parse_count(v: &Value) -> anyhow::Result<u32> {
        match v {
            Value::Int(i) => {
                u32::try_from(*i).map_err(|_e| anyhow::anyhow!("count must be a non-negative int"))
            }
            _ => anyhow::bail!("count must be an int"),
        }
    }

    mod mode_spec {
        use super::*;
        pub fn from_spec_value(v: &Value) -> anyhow::Result<Mode> {
            match String::from_spec_value(v)?.as_str() {
                "on" => Ok(Mode::On),
                "off" => Ok(Mode::Off),
                other => anyhow::bail!("bad mode: {other}"),
            }
        }
        pub fn spec_param_type() -> ParamType {
            ParamType::String
        }
    }

    fn by_name(fields: &[DriverField]) -> HashMap<&str, &DriverField> {
        fields.iter().map(|f| (f.name.as_str(), f)).collect()
    }

    /// A reference in an ordinary field is a parse error, not a literal. The
    /// shared decoder holds this rule for every driver.
    #[test]
    fn a_deferred_reference_is_rejected_in_an_ordinary_field() {
        let err = String::from_spec_value(&Value::String("${read://infra:role-arn}".to_string()))
            .expect_err("must reject");
        let msg = format!("{err:#}");
        assert!(msg.contains("deferred value reference"), "{msg}");

        // The container shapes refuse it too: `deps` is one of them.
        Vec::<String>::from_spec_value(&Value::List(vec![Value::String(
            "${read://a:b}".to_string(),
        )]))
        .expect_err("a list element");
        std::collections::HashMap::<String, String>::from_spec_value(&Value::Map(HashMap::from([
            ("k".to_string(), Value::String("${read://a:b}".to_string())),
        ])))
        .expect_err("a map value");
        // Keys too: the host's walk does not recurse into them, so a reference
        // there would never be resolved and would become a variable literally
        // named `${read://a:b}`.
        std::collections::HashMap::<String, String>::from_spec_value(&Value::Map(HashMap::from([
            ("${read://a:b}".to_string(), Value::String("1".to_string())),
        ])))
        .expect_err("a map key");
    }

    /// An unterminated `${` is accepted. Refusing it in every string field would
    /// fail a `run` containing `sed 's/${/X/'`, which has nothing to do with
    /// deferred values.
    #[test]
    fn a_string_that_does_not_tokenize_is_left_alone() {
        String::from_spec_value(&Value::String("sed 's/${/X/'".to_string()))
            .expect("a shell program is not heph's business");
    }

    /// An **unknown** kind is left alone: an ordinary field must accept every
    /// shell construct, because heph expands nothing there.
    #[test]
    fn an_unrelated_dollar_brace_is_not_reserved() {
        for ok in [
            "${OUT}",
            "${SRC_CFG}",
            "${FOO:-default}",
            "$$literal",
            "plain",
        ] {
            String::from_spec_value(&Value::String(ok.to_string()))
                .unwrap_or_else(|e| panic!("{ok} must still parse: {e:#}"));
        }
    }

    /// `Deferred<String>` accepts a reference, and every plain string too. So
    /// changing a field's type from `String` to it breaks no BUILD file.
    #[test]
    fn deferred_accepts_both_a_reference_and_a_literal() {
        use crate::driver::Deferred;
        let r = Deferred::<String>::from_spec_value(&Value::String("${read://a:b}".to_string()))
            .expect("a reference");
        assert_eq!(r.raw(), "${read://a:b}");
        let l = Deferred::<String>::from_spec_value(&Value::String("plain".to_string()))
            .expect("a literal");
        assert_eq!(l.raw(), "plain");
        // To the LSP it is still a string field.
        assert_eq!(Deferred::<String>::spec_param_type(), ParamType::String);
    }

    /// A def hash holds no address of a hashed input, so renaming a producer
    /// moves none: the key binds its content to its place. A `runtime_read`'s
    /// content is in no key, so its address stays.
    #[test]
    fn a_deferred_field_hashes_without_the_address_of_a_hashed_input() {
        use crate::driver::Deferred;
        use std::hash::{Hash as _, Hasher as _};
        let digest = |raw: &str| {
            let mut s = std::collections::hash_map::DefaultHasher::new();
            Deferred::<String>::new(raw).hash(&mut s);
            s.finish()
        };
        for (a, b, alike) in [
            ("v${read://a:b}", "v${read://c:d}", true),
            ("v${src://a:b}", "v${src://c:d}", true),
            ("v${read://a:b}", "v${src://a:b}", false),
            ("v${read://a:b}", "vread", false),
            ("v${runtime_read://a:b}", "v${runtime_read://c:d}", false),
            ("echo", "echoes", false),
        ] {
            assert_eq!(digest(a) == digest(b), alike, "{a} and {b}");
        }
    }

    /// A field that takes no reference refuses one that heph already split off
    /// (`Value::Template`) with the same words as one that arrives as text: a
    /// decoder that matches on `Value::String` must not call it a wrong type.
    #[test]
    fn string_field_refuses() {
        use crate::driver::targetdef::DependentsKey;
        use crate::driver::{Deferred, MaxAgeLocal, Timeout};
        let text = "${read://infra:role}";
        let split = || {
            Value::Template(Box::new(
                hcore::references::Template::of(text).expect("splits"),
            ))
        };
        fn check<T: FromSpecValue>(v: Value) {
            let err = T::from_spec_value(&v).err().expect("refused");
            assert!(
                format!("{err:#}").contains("this field does not accept one"),
                "{}: {err:#}",
                std::any::type_name::<T>()
            );
        }
        for v in [split(), Value::String(text.to_owned())] {
            check::<String>(v.clone());
            check::<Option<String>>(v.clone());
            check::<Vec<String>>(Value::List(vec![v.clone()]));
            check::<HashMap<String, String>>(Value::Map(HashMap::from([(
                "k".to_owned(),
                v.clone(),
            )])));
            check::<Timeout>(v.clone());
            check::<MaxAgeLocal>(v.clone());
            check::<DependentsKey>(v.clone());
            // A bare string is no environment.
            let env = HashMap::<String, Deferred<String>>::from_spec_value(&v).expect_err("bare");
            assert!(
                format!("{env:#}").contains("a variable needs a name"),
                "{env:#}"
            );
            assert_eq!(
                Deferred::<String>::from_spec_value(&v)
                    .expect("takes one")
                    .raw(),
                text
            );
        }
    }

    /// An env-shaped map takes a reference in a value, never in a key, and no
    /// bare string: a variable needs a name.
    #[test]
    fn a_deferred_env_map_accepts_references_in_values_only() {
        use crate::driver::Deferred;
        type M = HashMap<String, Deferred<String>>;
        let r = "${read://infra:role}";

        let m = M::from_spec_value(&Value::Map(HashMap::from([
            ("ROLE".to_string(), Value::String(r.to_string())),
            ("PLAIN".to_string(), Value::String("x".to_string())),
        ])))
        .expect("a reference in a value");
        assert_eq!(m["ROLE"].raw(), r);
        assert_eq!(m["PLAIN"].raw(), "x");

        let err = M::from_spec_value(&Value::Map(HashMap::from([(
            r.to_string(),
            Value::String("x".to_string()),
        )])))
        .expect_err("a reference in a key");
        assert!(
            err.to_string().contains("deferred value reference"),
            "{err}"
        );

        // No bare-string shorthand: `env = "X"` names no variable.
        let err = M::from_spec_value(&Value::String("X".to_string())).expect_err("bare string");
        assert!(
            err.to_string()
                .contains("expected {string: string} (NAME: value), got: \"X\""),
            "{err}"
        );
        assert!(M::from_spec_value(&Value::Null()).expect("null").is_empty());
        assert_eq!(M::spec_param_type(), ParamType::map(ParamType::String));
    }

    /// A keyed list map (an image's `layers_by_platform`): each value takes
    /// a string or a list, and the type, the LSP and the errors all say so;
    /// the map itself has no shorthand, since a missing key is a missing
    /// platform, not a default one.
    #[test]
    fn a_keyed_list_map_takes_both_value_shapes_and_names_them() {
        type M = std::collections::BTreeMap<String, Vec<String>>;
        let s = |v: &str| Value::String(v.to_string());

        let m = M::from_spec_value(&Value::Map(HashMap::from([
            ("linux/amd64".to_string(), s(":a")),
            (
                "linux/arm64".to_string(),
                Value::List(vec![s(":b"), s(":c")]),
            ),
        ])))
        .expect("both value shapes");
        assert_eq!(m["linux/amd64"], vec![":a"]);
        assert_eq!(m["linux/arm64"], vec![":b", ":c"]);

        assert_eq!(M::spec_param_type().render(), "map[string | list[string]]");

        let err = format!(
            "{:#}",
            M::from_spec_value(&Value::Map(HashMap::from([(
                "linux/amd64".to_string(),
                Value::Int(1),
            )])))
            .expect_err("an int value")
        );
        assert!(
            err.contains("linux/amd64") && err.contains("string or [string]"),
            "names the key and both shapes: {err}"
        );

        for bare in [s(":a"), Value::List(vec![s(":a")])] {
            let err = format!(
                "{:#}",
                M::from_spec_value(&bare).expect_err("no map shorthand")
            );
            assert!(
                err.contains("{string: string | [string]}"),
                "names both value shapes: {err}"
            );
        }
    }

    /// The per-field flag is the field's own type, not the driver's: the one
    /// `Deferred` field of a mixed spec says so, and its neighbours do not.
    /// `${param:…}` is refused in every field without it.
    #[test]
    fn the_derive_flags_each_deferrable_field() {
        use crate::driver::Deferred;

        #[derive(Spec)]
        struct Mixed {
            run: Vec<Deferred<String>>,
            env: HashMap<String, Deferred<String>>,
            role: Option<Deferred<String>>,
            deps: Vec<String>,
            out: String,
        }

        let schema = Mixed::schema();
        let deferred: HashMap<&str, bool> = schema
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.deferred))
            .collect();
        assert_eq!(
            deferred,
            HashMap::from([
                ("run", true),
                ("env", true),
                ("role", true),
                ("deps", false),
                ("out", false),
            ])
        );
        assert!(!DriverField::new("x", ParamType::String, "", false).deferred);

        // Every field is optional, so an empty config decodes.
        let m = Mixed::from(&HashMap::new()).expect("empty config");
        assert!(m.run.is_empty() && m.env.is_empty() && m.role.is_none());
        assert!(m.deps.is_empty() && m.out.is_empty());
    }

    /// The driver's `accepts_deferred` flag is derived from the field types, so
    /// changing one field's type is enough. An author could forget a separate
    /// attribute. The host would then refuse a reference and say that the driver
    /// does not take one, although it does.
    #[test]
    fn the_derive_reports_whether_any_field_is_deferrable() {
        use crate::driver::Deferred;

        #[derive(Spec)]
        struct Plain {
            run: Vec<String>,
        }
        #[derive(Spec)]
        struct One {
            role: Deferred<String>,
        }
        #[derive(Spec)]
        struct InAList {
            run: Vec<Deferred<String>>,
        }

        assert!(!Plain::schema().accepts_deferred);
        assert!(One::schema().accepts_deferred);
        assert!(InAList::schema().accepts_deferred);
        // To the LSP the field is still an ordinary string.
        let one = One::schema();
        let by_name: HashMap<&str, &DriverField> =
            one.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name["role"].ty, ParamType::String);

        // The same derive decodes them, so the schema flag and the decoder
        // cannot disagree about which fields take a reference.
        let plain = Plain::from(&HashMap::from([(
            "run".to_string(),
            Value::List(vec![Value::String("echo".to_string())]),
        )]))
        .expect("a literal");
        assert_eq!(plain.run, ["echo"]);
        let one = One::from(&HashMap::from([(
            "role".to_string(),
            Value::String("${read://a:b}".to_string()),
        )]))
        .expect("a reference");
        assert_eq!(one.role.raw(), "${read://a:b}");
        let in_a_list = InAList::from(&HashMap::from([(
            "run".to_string(),
            Value::List(vec![Value::String("${read://a:b}".to_string())]),
        )]))
        .expect("a reference in a list");
        assert_eq!(in_a_list.run[0].raw(), "${read://a:b}");
    }

    #[test]
    fn parses_fields_and_applies_defaults() {
        let spec = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("echo".to_string())),
            ("mode".to_string(), Value::String("on".to_string())),
        ]))
        .unwrap();
        assert_eq!(spec.run, vec!["echo"]);
        assert!(spec.deps.is_empty());
        assert_eq!(spec.count, 1, "default override honored");
        assert_eq!(spec.mode, Mode::On);
    }

    #[test]
    fn rename_maps_config_key_to_field() {
        let spec = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("mode".to_string(), Value::String("off".to_string())),
            (
                "out".to_string(),
                Value::List(vec![Value::String("a.o".to_string())]),
            ),
        ]))
        .unwrap();
        assert_eq!(spec.outputs.get(""), Some(&vec!["a.o".to_string()]));
    }

    #[test]
    fn unknown_key_is_rejected() {
        let err = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("mode".to_string(), Value::String("off".to_string())),
            ("bogus".to_string(), Value::Bool(true)),
        ]))
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown option `bogus`"),
            "{err:#}"
        );
    }

    /// The error for a mistyped option names the nearest option and lists the
    /// valid ones. It does so in the hints a host shows, and inline in the text,
    /// which is all that heph gets from a cdylib driver. Every `Spec`-derived
    /// driver has its unknown-key check from this expansion, so one derived
    /// struct stands for all of them. The test is here because `htspec-derive`
    /// cannot run its own expansion.
    #[test]
    fn typo_option_did_you_mean_every_spec_driver() {
        use hcore::diagnostic::{Hint, HintKind};
        let err = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("dep".to_string(), Value::Null()),
        ]))
        .unwrap_err();
        let unknown = hcore::hmemoizer::downcast_chain_ref::<UnknownOptions>(&err)
            .expect("the typed error rides the chain");
        assert_eq!(unknown.message(), "unknown option `dep`");
        assert_eq!(
            unknown.hints(),
            vec![
                Hint::new(HintKind::DidYouMean, "deps"),
                Hint::new(
                    HintKind::ValidValues,
                    "valid options: run, deps, env, out, count, mode"
                ),
            ]
        );
        assert_eq!(
            format!("{err:#}"),
            "unknown option `dep`; did you mean `deps`? \
             (valid options: run, deps, env, out, count, mode)"
        );
        assert_eq!(error_option(&err), Some("dep"), "the location stays");

        // A nested `SpecStruct` uses the same expansion. A key with no near
        // option gets the valid options only.
        let v = Value::Map(HashMap::from([
            ("a".to_string(), Value::String("x".to_string())),
            ("bees".to_string(), Value::Null()),
        ]));
        let err = Nested::from_spec_value(&v).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "unknown option `bees`; did you mean `bee`? (valid options: a, bee)"
        );
        let v = Value::Map(HashMap::from([("zzzz".to_string(), Value::Null())]));
        let err = Nested::from_spec_value(&v).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "unknown option `zzzz` (valid options: a, bee)"
        );
    }

    /// Several unknown keys: each near miss says which key it replaces, as a
    /// sentence, not a bare name.
    #[test]
    fn several_unknown_options_each_say_their_key() {
        use hcore::diagnostic::{Hint, HintKind};
        let err = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("dep".to_string(), Value::Null()),
            ("evn".to_string(), Value::Null()),
            ("zzzz".to_string(), Value::Null()),
        ]))
        .unwrap_err();
        let unknown = hcore::hmemoizer::downcast_chain_ref::<UnknownOptions>(&err).expect("typed");
        assert_eq!(unknown.message(), "unknown options `dep`, `evn`, `zzzz`");
        assert_eq!(
            unknown.hints()[..2],
            [
                Hint::new(HintKind::Other, "for `dep`, did you mean `deps`?"),
                Hint::new(HintKind::Other, "for `evn`, did you mean `env`?"),
            ]
        );
    }

    /// The whole message: every unknown key, sorted, known keys (a renamed one
    /// included) left out, near-miss names and non-ASCII reported verbatim.
    #[test]
    fn unknown_keys_message_lists_every_unknown_key_sorted() {
        let err = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("out".to_string(), Value::Null()),
            ("outputs".to_string(), Value::Null()),
            ("runs".to_string(), Value::Null()),
            ("é".to_string(), Value::Null()),
            ("".to_string(), Value::Null()),
            ("Run".to_string(), Value::Null()),
        ]))
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "unknown options ``, `Run`, `outputs`, `runs`, `é`; \
             for `Run`, did you mean `run`?; for `runs`, did you mean `run`? \
             (valid options: run, deps, env, out, count, mode)"
        );
    }

    /// A bad field is reported before an unknown key: the fields are parsed
    /// first, the leftovers checked last.
    #[test]
    fn a_field_error_is_reported_before_unknown_keys() {
        let err = DemoSpec::from(&HashMap::from([
            ("count".to_string(), Value::Bool(true)),
            ("bogus".to_string(), Value::Null()),
        ]))
        .unwrap_err();
        assert_eq!(format!("{err:#}"), "parse `count`: count must be an int");

        let err =
            ReqSpec::from(&HashMap::from([("bogus".to_string(), Value::Null())])).unwrap_err();
        assert_eq!(format!("{err:#}"), "missing required `name`");
    }

    /// `KEYS` are the keys the config is read by (a renamed field's new
    /// name), in the schema's order.
    #[test]
    fn spec_fields_keys_name_the_schema_fields_in_order() {
        let names: Vec<_> = <DemoSpec as SpecFields>::schema()
            .fields
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, DemoSpec::KEYS);
        assert_eq!(
            DemoSpec::KEYS,
            ["run", "deps", "env", "out", "count", "mode"]
        );
    }

    /// An out-of-range `u32` says what is accepted in a BUILD author's words.
    #[test]
    fn a_negative_u32_names_the_accepted_range() {
        for (v, shown) in [
            (Value::Int(-1), "-1"),
            (Value::Int(4_294_967_296), "4294967296"),
            (Value::Uint(u64::MAX), "18446744073709551615"),
        ] {
            let err = u32::from_spec_value(&v).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "invalid: expected a non-negative integer of at most 4294967295, got: {shown}"
                )
            );
        }
    }

    /// A `NonZeroU64` takes any positive int, either sign of storage, and
    /// refuses zero and negatives in a BUILD author's words.
    #[test]
    fn a_non_zero_u64_is_a_positive_integer() {
        let ok = |v| std::num::NonZeroU64::from_spec_value(&v).unwrap().get();
        assert_eq!(ok(Value::Int(1)), 1);
        assert_eq!(ok(Value::Int(i64::MAX)), i64::MAX.unsigned_abs());
        assert_eq!(ok(Value::Uint(u64::MAX)), u64::MAX);
        for (v, shown) in [
            (Value::Int(0), "0"),
            (Value::Uint(0), "0"),
            (Value::Int(-3), "-3"),
        ] {
            let err = std::num::NonZeroU64::from_spec_value(&v).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!("invalid: expected a positive integer, got: {shown}")
            );
        }
        let err = std::num::NonZeroU64::from_spec_value(&Value::String("1".into())).unwrap_err();
        assert!(
            format!("{err:#}").starts_with("invalid: expected int, got:"),
            "{err:#}"
        );
    }

    #[derive(SpecStruct, Debug, PartialEq)]
    struct Nested {
        a: String,
        #[spec(rename = "bee")]
        b: Vec<String>,
    }

    #[test]
    fn spec_struct_parses_and_rejects_unknown_keys() {
        let v = Value::Map(HashMap::from([
            ("a".to_string(), Value::String("x".to_string())),
            ("bee".to_string(), Value::String("y".to_string())),
        ]));
        assert_eq!(
            Nested::from_spec_value(&v).unwrap(),
            Nested {
                a: "x".to_string(),
                b: vec!["y".to_string()],
            }
        );
        let v = Value::Map(HashMap::from([
            ("a".to_string(), Value::String("x".to_string())),
            ("b".to_string(), Value::Null()),
            ("z".to_string(), Value::Null()),
        ]));
        assert_eq!(
            format!("{:#}", Nested::from_spec_value(&v).unwrap_err()),
            "unknown options `b`, `z` (valid options: a, bee)"
        );
    }

    #[test]
    fn parse_error_carries_field_context() {
        let err = DemoSpec::from(&HashMap::from([
            ("run".to_string(), Value::String("x".to_string())),
            ("mode".to_string(), Value::String("off".to_string())),
            ("count".to_string(), Value::Bool(true)),
        ]))
        .unwrap_err();
        assert!(format!("{err:#}").contains("parse `count`"), "{err:#}");
    }

    #[derive(Spec, Debug)]
    struct ReqSpec {
        #[spec(required)]
        name: String,
        tags: Vec<String>,
    }

    #[test]
    fn required_field_absent_is_an_error() {
        // A required field that is absent fails the parse and is flagged in the
        // schema; an optional one still defaults.
        let err = ReqSpec::from(&HashMap::new()).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing required `name`"),
            "{err:#}"
        );
        let spec = ReqSpec::from(&HashMap::from([(
            "name".to_string(),
            Value::String("x".into()),
        )]))
        .unwrap();
        assert_eq!(spec.name, "x");
        assert!(spec.tags.is_empty());
        let schema = ReqSpec::schema();
        let by = by_name(&schema.fields);
        assert!(by["name"].required);
        assert!(!by["tags"].required);
    }

    /// `from` borrows: the caller keeps its config and may parse the same map
    /// again. So every driver's `parse` decodes straight out of the shared
    /// `Arc<TargetSpec>` and does not deep-clone the config first. For a
    /// `go_compile` target, such a clone copies one entry per transitive lib,
    /// for every target of every run. A signature that took the map by value
    /// would fail to compile here.
    #[test]
    fn from_borrows_the_config_and_leaves_it_reusable() {
        let config = HashMap::from([
            ("run".to_string(), Value::String("echo".to_string())),
            ("mode".to_string(), Value::String("on".to_string())),
        ]);

        let first = DemoSpec::from(&config).expect("first parse");
        let second = DemoSpec::from(&config).expect("second parse from the same map");

        assert_eq!(first.run, second.run);
        assert_eq!(first.mode, second.mode);
        // The source map is untouched: `from` never drains it.
        assert_eq!(config.len(), 2);
    }

    #[test]
    fn schema_mirrors_field_types_and_overrides() {
        let schema = DemoSpec::schema();
        let f = by_name(&schema.fields);
        assert_eq!(f["run"].ty, Vec::<String>::spec_param_type());
        assert_eq!(f["run"].ty.render(), "string | list[string]");
        assert_eq!(f["run"].doc, "Command to run.");
        // `rename` surfaces the config key, not the field name.
        assert!(f.contains_key("out"));
        assert!(!f.contains_key("outputs"));
        // `ty` override wins over the field type.
        assert_eq!(f["count"].ty, ParamType::Int);
        // `with` module supplies the schema type.
        assert_eq!(f["mode"].ty, ParamType::String);
    }

    // --- SpecUnion ---

    #[derive(SpecUnion, Debug, PartialEq)]
    enum Strings {
        Flat(Vec<String>),
        Grouped(HashMap<String, Vec<String>>),
    }

    #[test]
    fn union_tries_variants_in_order() {
        let flat =
            Strings::from_spec_value(&Value::List(vec![Value::String("a".to_string())])).unwrap();
        assert_eq!(flat, Strings::Flat(vec!["a".to_string()]));
    }

    #[test]
    fn union_param_type_flattens_members() {
        // Flat = string | list[string]; Grouped adds map[...]; dups collapse.
        let r = Strings::spec_param_type().render();
        assert_eq!(r, "string | list[string] | map[string | list[string]]");
    }

    // --- SpecEnum ---

    #[derive(SpecEnum, Debug, PartialEq, Default)]
    enum Codegen {
        #[default]
        #[spec(skip)]
        None,
        Copy,
        InPlace,
        #[spec(rename = "in-place-v2")]
        InPlaceV2,
    }

    #[test]
    fn enum_parses_snake_case_and_rename() {
        assert_eq!(
            Codegen::from_spec_value(&Value::String("copy".to_string())).unwrap(),
            Codegen::Copy
        );
        // CamelCase ident lowers to snake_case by default.
        assert_eq!(
            Codegen::from_spec_value(&Value::String("in_place".to_string())).unwrap(),
            Codegen::InPlace
        );
        // `rename` overrides the spelling.
        assert_eq!(
            Codegen::from_spec_value(&Value::String("in-place-v2".to_string())).unwrap(),
            Codegen::InPlaceV2
        );
    }

    #[test]
    fn enum_default_variant_accepts_null_but_not_its_name() {
        // A `#[default]` variant maps null → default.
        assert_eq!(
            Codegen::from_spec_value(&Value::Null()).unwrap(),
            Codegen::None
        );
        // `#[spec(skip)]` means the string "none" is *not* a valid variant.
        let err = Codegen::from_spec_value(&Value::String("none".to_string())).unwrap_err();
        assert!(format!("{err:#}").contains("expected one of"), "{err:#}");
    }

    /// The schema is exactly the spellings the parser accepts: renamed, never
    /// a skipped variant. Every literal it lists must parse, and a skipped
    /// variant's snake_case name is neither listed nor parsed.
    #[test]
    fn enum_param_type_lists_exactly_the_accepted_spellings() {
        let ty = Codegen::spec_param_type();
        assert_eq!(
            ty,
            ParamType::Union(vec![
                ParamType::literal("copy"),
                ParamType::literal("in_place"),
                ParamType::literal("in-place-v2"),
            ])
        );
        for l in ty.literals() {
            Codegen::from_spec_value(&Value::String(l.to_string()))
                .unwrap_or_else(|e| panic!("schema lists {l:?}, parser refuses it: {e:#}"));
        }
        assert!(!ty.matches(&Value::String("none".to_string())));
    }

    // --- SpecStruct ---

    /// A nested object: `{enabled, remote, history}` with per-key defaults.
    #[derive(SpecStruct, Debug, PartialEq)]
    struct CacheCfg {
        #[spec(rename = "enabled", default = true)]
        local: bool,
        #[spec(default = true)]
        remote: bool,
        #[spec(default = 1u32, parse = parse_count)]
        history: u32,
    }

    fn cache_map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn struct_parses_known_keys_with_defaults() {
        let cfg = CacheCfg::from_spec_value(&cache_map(&[("remote", Value::Bool(false))])).unwrap();
        assert_eq!(
            cfg,
            CacheCfg {
                local: true,
                remote: false,
                history: 1
            }
        );
    }

    #[test]
    fn struct_rejects_unknown_key_and_non_map() {
        let unknown =
            CacheCfg::from_spec_value(&cache_map(&[("bogus", Value::Bool(true))])).unwrap_err();
        assert!(
            format!("{unknown:#}").contains("unknown option `bogus`"),
            "{unknown:#}"
        );
        let not_map = CacheCfg::from_spec_value(&Value::Bool(true)).unwrap_err();
        assert!(
            format!("{not_map:#}").contains("expected a map"),
            "{not_map:#}"
        );
    }

    #[test]
    fn struct_param_type_is_map_of_value_union() {
        // Heterogeneous field types collapse to map[bool | int].
        assert_eq!(CacheCfg::spec_param_type().render(), "map[bool | int]");
    }

    #[test]
    fn keyed_type_names_the_keys() {
        assert_eq!(
            CacheCfg::keyed_param_type().render(),
            "struct(enabled: bool | null, remote: bool | null, history: int)"
        );
    }

    /// The keyed type takes a `None` where the parser does, and only there; it
    /// refuses a key the parser does not know, and a value of another field's
    /// type.
    #[test]
    fn keyed_type_agrees_with_the_parser() {
        let ty = CacheCfg::keyed_param_type();
        for (entry, ok) in [
            (("enabled", Value::Null()), true),
            (("enabled", Value::Bool(false)), true),
            (("enabled", Value::Int(1)), false),
            (("history", Value::Null()), false),
            (("history", Value::Int(2)), true),
            (("local", Value::Bool(true)), false),
        ] {
            let v = cache_map(&[entry]);
            assert_eq!(CacheCfg::from_spec_value(&v).is_ok(), ok, "parser: {v:?}");
            assert_eq!(ty.matches(&v), ok, "schema: {v:?}");
        }
        assert!(ty.matches(&cache_map(&[])));
    }
}
