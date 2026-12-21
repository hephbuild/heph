//! A target's declared `params`, applied to its spec after `get`.
//!
//! The host carries this for every provider (I4): a BUILD file, a cdylib and
//! an in-process provider all hand back `${param:<name>}` in their config and
//! never substitute it themselves. Two steps:
//!
//! - **The address's args**, on every target, must each be a declared param,
//!   or one of its address args (the target's own when its meta names them,
//!   [`TargetMeta::address_args`]: plugin-go's probe's `tool`; else its
//!   provider's, [`Provider::address_args`]: fs's `f`), and a param's value
//!   must be a [`ParamValue`]. A target with no params takes only its
//!   address args; a BUILD target, whose provider declares none and which
//!   cannot name its own, takes no args at all.
//! - **`${param:<name>}`** in the config of a target that declares params is
//!   replaced by the bound value, or the default. Only in a field whose
//!   [`DriverField::deferred`] says it is data; anywhere else it could choose
//!   an edge, an output or a runner, so it is refused (I4). A value is
//!   inserted verbatim and never re-tokenized as a template: [`ParamValue`]
//!   holds no `${`, and the string is checked again after the substitution in
//!   case two pieces join into one.
//!
//! A target with no params is never walked, so its config is moved, not
//! copied, and bash's `${param:offset}` survives in it.
//!
//! [`DriverField::deferred`]: hplugin::driver::DriverField::deferred
//! [`Provider::address_args`]: hplugin::provider::Provider::address_args
//! [`TargetMeta::address_args`]: hplugin::provider::TargetMeta::address_args
//!
//! A provider may also refuse an arg itself ([`GetError::ArgRefused`]);
//! [`refused_by_provider`] says it as this check would.
//!
//! [`GetError::ArgRefused`]: hplugin::provider::GetError::ArgRefused

use hcore::diagnostic::{Diagnostic, Hint, HintKind, Stage};
use hcore::htvalue::Value;
use hcore::template::{self, Piece};
use hmodel::htaddr::{Addr, InvalidParamValue, ParamName, ParamValue};
use hplugin::driver::DriverSchema;
use hplugin::error::{BindForm, FamilyUnbound, TargetFailure};
use hplugin::param_ref::{
    PARAM_OPEN, claimed_in, claims, mentions, nested_claim, refused_outside_deferrable,
};
use hplugin::provider::{ArgRefused, TargetMeta, TargetSpec};
use std::fmt;

/// Why a target's params refused its address or its config. Matched by type,
/// never by text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParamError {
    /// The address binds an arg that is neither a declared param nor one of
    /// the provider's args for the target.
    #[error(
        "{addr}: `{arg}` is not an arg of this target; {}",
        Accepts { params: declared, provider: provider_args }
    )]
    UndeclaredArg {
        addr: Addr,
        arg: String,
        /// The params the target declares, sorted.
        declared: Vec<ParamName>,
        /// The provider whose `get` answered `addr`: whose target refused
        /// the arg. A `Box<str>`, not a `String`, to keep the error within
        /// `result_large_err`'s bound.
        provider: Box<str>,
        /// Its address args, sorted: its own when its meta names them
        /// (`TargetMeta::address_args`), else the provider's
        /// ([`Provider::address_args`]), less any that is also a param.
        ///
        /// [`Provider::address_args`]: hplugin::provider::Provider::address_args
        provider_args: Vec<String>,
        /// The required params (no default) `addr` leaves unbound, sorted:
        /// what a command that runs the target still has to bind.
        required: Vec<ParamName>,
    },
    /// The address binds a declared param to a value that is not a
    /// [`ParamValue`]. `error` is said in the text, so it is not also the
    /// source (a chain reader would say it twice).
    #[error("{addr}: param `{param}`: {error}")]
    InvalidValue {
        addr: Addr,
        param: ParamName,
        error: InvalidParamValue,
    },
    /// `${param:…}` in a field that does not take one: it would let a value
    /// choose an edge, an output or a runner (I4). Also a reference inside a
    /// map key, or nested inside another `${…}`.
    #[error(
        "{addr}: `{field}` holds `{reference}`, and a param can only be substituted into a \
         field that takes deferred values; `{field}` shapes the target"
    )]
    NotDeferrable {
        addr: Addr,
        field: String,
        reference: String,
        /// The driver's options that do take one, sorted; empty when it has
        /// none, or its schema is unknown.
        deferrable: Vec<String>,
    },
    /// `${param:<name>}` names no declared param.
    #[error(
        "{addr}: `{field}` references `${{param:{name}}}`, which is not a param of this target; \
         it declares {}",
        Names(declared)
    )]
    UndeclaredRef {
        addr: Addr,
        field: String,
        name: String,
        declared: Vec<ParamName>,
    },
    /// Substituting joined a value with the text around it into a new `${…}`
    /// (a value ending in `$` before a literal `{`). A value never re-enters
    /// templating (I4).
    #[error(
        "{addr}: `{field}`: substituting {} would form a new `${{…}}` reference; a param's \
         value is never templated",
        Names(params)
    )]
    Retemplated {
        addr: Addr,
        field: String,
        params: Vec<ParamName>,
    },
    /// A string mentions `${param:` but does not tokenize as a template (an
    /// unterminated `${` somewhere in it), so nothing in it can be
    /// substituted: the reference would reach the driver as literal text.
    #[error(
        "{addr}: `{field}` mentions `${{param:…}}` but is not a well-formed template (an \
         unterminated `${{`), so no param can be substituted into it"
    )]
    Malformed { addr: Addr, field: String },
}

/// What a target takes, for [`ParamError::UndeclaredArg`].
struct Accepts<'a> {
    params: &'a [ParamName],
    provider: &'a [String],
}

impl fmt::Display for Accepts<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn list<T: fmt::Display>(f: &mut fmt::Formatter<'_>, items: &[T]) -> fmt::Result {
            for (i, n) in items.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "`{n}`")?;
            }
            Ok(())
        }
        match (self.params.is_empty(), self.provider.is_empty()) {
            (true, true) => f.write_str("it takes no args"),
            (false, true) => {
                f.write_str("it takes only its params ")?;
                list(f, self.params)
            }
            (true, false) => {
                f.write_str("it takes only its provider's args ")?;
                list(f, self.provider)
            }
            (false, false) => {
                f.write_str("it takes only its params ")?;
                list(f, self.params)?;
                f.write_str(" and its provider's args ")?;
                list(f, self.provider)
            }
        }
    }
}

/// `` `a`, `b` `` for a list of names, or "no params".
struct Names<'a>(&'a [ParamName]);

impl fmt::Display for Names<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("no params");
        }
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "`{n}`")?;
        }
        Ok(())
    }
}

/// Check `spec.addr`'s args against `meta`'s params and the address args
/// the target takes: `meta`'s own when it names them, else `address_args`
/// (sorted) of `provider`, the provider whose `get` answered it; and
/// substitute `${param:…}` into the config. `schema` is asked for the
/// driver's schema only once a reference has been found.
///
/// The args are checked for every target. Returns `spec` itself, untouched
/// and uncopied, when `meta` declares no params.
pub(crate) fn apply(
    mut spec: TargetSpec,
    meta: Option<&TargetMeta>,
    provider: &str,
    address_args: &[Box<str>],
    schema: impl FnOnce(&str) -> Option<DriverSchema>,
) -> Result<TargetSpec, ParamError> {
    check_args(&spec.addr, meta, provider, address_args)?;
    let Some(meta) = meta.filter(|m| !m.params.is_empty()) else {
        return Ok(spec);
    };
    if !spec
        .config
        .iter()
        .any(|(k, v)| k.contains(PARAM_OPEN) || mentions(v))
    {
        return Ok(spec);
    }

    let schema = schema(&spec.driver);
    let ctx = Ctx {
        addr: &spec.addr,
        meta,
        schema: schema.as_ref(),
    };
    // Sorted, so which of two bad fields is reported never depends on hash
    // order.
    let mut keys: Vec<&String> = spec
        .config
        .iter()
        .filter(|(k, v)| k.contains(PARAM_OPEN) || mentions(v))
        .map(|(k, _)| k)
        .collect();
    keys.sort_unstable();
    let mut edits: Vec<(String, Value)> = Vec::new();
    for key in keys {
        if let Some(r) = claimed_in(key) {
            return Err(ctx.not_deferrable(key, r));
        }
        let deferrable = schema
            .as_ref()
            .and_then(|s| s.fields.iter().find(|f| f.name == *key))
            .is_some_and(|f| f.deferred);
        let Some(v) = spec.config.get(key) else {
            continue;
        };
        // The rule plugin-buildfile checks at evaluation, too.
        if !deferrable {
            if let Some((at, r)) = refused_outside_deferrable(v, key) {
                return Err(ctx.not_deferrable(&at, &r));
            }
            continue;
        }
        if let Some(new) = ctx.value(v, key)? {
            edits.push((key.clone(), new));
        }
    }
    for (k, v) in edits {
        spec.config.insert(k, v);
    }
    Ok(spec)
}

/// Every arg is a declared param with a valid value, or an address arg the
/// target takes: `meta`'s own, else the provider's `address_args` (sorted).
fn check_args(
    addr: &Addr,
    meta: Option<&TargetMeta>,
    provider: &str,
    address_args: &[Box<str>],
) -> Result<(), ParamError> {
    let own = meta.and_then(|m| m.address_args.as_ref());
    let takes = |k: &str| match own {
        Some(own) => own.contains(k),
        None => address_args.binary_search_by(|a| (**a).cmp(k)).is_ok(),
    };
    for (k, v) in &addr.args {
        if let Some((name, _)) = meta.and_then(|m| m.params.get_key_value(k.as_str())) {
            ParamValue::check(v).map_err(|rule| ParamError::InvalidValue {
                addr: addr.clone(),
                param: name.clone(),
                error: InvalidParamValue {
                    value: v.clone(),
                    rule,
                },
            })?;
        } else if !takes(k) {
            return Err(undeclared_arg(addr, k, meta, provider, address_args));
        }
    }
    Ok(())
}

/// The refusal `provider`'s `get` made of one of `addr`'s args
/// ([`GetError::ArgRefused`]), as the engine's own check would have said it:
/// what it takes, sorted, an arg that is also a param said once, as a param,
/// and the required params `addr` leaves unbound.
///
/// [`GetError::ArgRefused`]: hplugin::provider::GetError::ArgRefused
pub(crate) fn refused_by_provider(addr: &Addr, provider: &str, r: ArgRefused) -> ParamError {
    let mut declared = r.params;
    declared.sort_unstable();
    declared.dedup();
    let mut provider_args: Vec<String> = r
        .address_args
        .into_iter()
        .filter(|a| declared.binary_search_by(|p| p.as_str().cmp(a)).is_err())
        .collect();
    provider_args.sort_unstable();
    provider_args.dedup();
    let mut required: Vec<ParamName> = r
        .required
        .into_iter()
        .filter(|p| !addr.args.contains_key(p.as_str()))
        .collect();
    required.sort_unstable();
    required.dedup();
    ParamError::UndeclaredArg {
        addr: addr.clone(),
        arg: r.arg,
        declared,
        provider: provider.into(),
        provider_args,
        required,
    }
}

/// Whether `e` says `addr` names no target: no provider has one by that
/// name ([`TargetNotFoundError`] anywhere in the chain), or the target that
/// answers it takes no such arg ([`refused_arg`]). What gc and the matcher
/// walks read as "gone"; any other error is a failure to resolve, not an
/// absence.
///
/// [`TargetNotFoundError`]: crate::engine::error::TargetNotFoundError
pub(crate) fn names_no_target(addr: &Addr, e: &anyhow::Error) -> bool {
    hcore::hmemoizer::downcast_chain_ref::<crate::engine::error::TargetNotFoundError>(e).is_some()
        || refused_arg(addr, e).is_some()
}

/// The refusal of `arg`, naming everything `addr`'s target takes: its
/// params, and its address args (`meta`'s own, else the provider's
/// `address_args`) less those.
fn undeclared_arg(
    addr: &Addr,
    arg: &str,
    meta: Option<&TargetMeta>,
    provider: &str,
    address_args: &[Box<str>],
) -> ParamError {
    let declared: Vec<ParamName> = meta
        .map(|m| m.params.keys().cloned().collect())
        .unwrap_or_default();
    let not_a_param = |a: &&str| !meta.is_some_and(|m| m.params.contains_key(*a));
    // Both sorted and distinct, so the result is too.
    let provider_args: Vec<String> = match meta.and_then(|m| m.address_args.as_ref()) {
        Some(own) => own
            .iter()
            .map(|a| &**a)
            .filter(not_a_param)
            .map(str::to_owned)
            .collect(),
        None => address_args
            .iter()
            .map(|a| &**a)
            .filter(not_a_param)
            .map(str::to_owned)
            .collect(),
    };
    ParamError::UndeclaredArg {
        addr: addr.clone(),
        arg: arg.to_owned(),
        declared,
        provider: provider.into(),
        provider_args,
        required: meta.map(|m| m.unbound_params(addr)).unwrap_or_default(),
    }
}

struct Ctx<'a> {
    addr: &'a Addr,
    meta: &'a TargetMeta,
    schema: Option<&'a DriverSchema>,
}

impl Ctx<'_> {
    fn not_deferrable(&self, field: &str, reference: &str) -> ParamError {
        let mut deferrable: Vec<String> = self
            .schema
            .map(|s| {
                s.fields
                    .iter()
                    .filter(|f| f.deferred)
                    .map(|f| f.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        deferrable.sort_unstable();
        ParamError::NotDeferrable {
            addr: self.addr.clone(),
            field: field.to_owned(),
            reference: reference.to_owned(),
            deferrable,
        }
    }

    /// `v`, in a field that takes deferred values, with its references
    /// substituted, or `None` when nothing changed.
    fn value(&self, v: &Value, path: &str) -> Result<Option<Value>, ParamError> {
        match v {
            Value::String(s) if s.contains(PARAM_OPEN) => {
                Ok(self.string(s, path)?.map(Value::String))
            }
            Value::List(items) => {
                let mut out: Option<Vec<Value>> = None;
                for (i, item) in items.iter().enumerate() {
                    if !mentions(item) {
                        continue;
                    }
                    if let Some(new) = self.value(item, &format!("{path}[{i}]"))? {
                        let out = out.get_or_insert_with(|| items.clone());
                        if let Some(slot) = out.get_mut(i) {
                            *slot = new;
                        }
                    }
                }
                Ok(out.map(Value::List))
            }
            Value::Map(m) => {
                let mut keys: Vec<&String> = m
                    .iter()
                    .filter(|(k, v)| k.contains(PARAM_OPEN) || mentions(v))
                    .map(|(k, _)| k)
                    .collect();
                keys.sort_unstable();
                let mut out: Option<std::collections::HashMap<String, Value>> = None;
                for k in keys {
                    let at = format!("{path}.{k}");
                    // A key is never substituted: an env var's name, a dep's
                    // label, is shape.
                    if let Some(r) = claimed_in(k) {
                        return Err(self.not_deferrable(&at, r));
                    }
                    if let Some(item) = m.get(k)
                        && let Some(new) = self.value(item, &at)?
                    {
                        out.get_or_insert_with(|| m.clone()).insert(k.clone(), new);
                    }
                }
                Ok(out.map(Value::Map))
            }
            _ => Ok(None),
        }
    }

    /// `s` with its `${param:…}` substituted, or `None` when it claims none.
    fn string(&self, s: &str, field: &str) -> Result<Option<String>, ParamError> {
        // An unterminated `${` is not a template. Here the string mentions
        // `${param:` (the caller's gate) in a target that declares params, so
        // a reference in it could not be substituted: refused, typed, before
        // any driver or deferred walk sees the literal.
        let Ok(pieces) = template::parse(s) else {
            return Err(ParamError::Malformed {
                addr: self.addr.clone(),
                field: field.to_owned(),
            });
        };
        // A reference inside one heph does not claim is refused even here.
        if let Some(inner) = nested_claim(&pieces) {
            return Err(self.not_deferrable(field, inner));
        }
        if !pieces
            .iter()
            .any(|p| matches!(p, Piece::Ref(r) if claims(r)))
        {
            return Ok(None);
        }

        let mut out = String::with_capacity(s.len());
        // The references left in place, in order: what the result must
        // tokenize back to.
        let mut kept: Vec<&str> = Vec::new();
        let mut substituted: Vec<ParamName> = Vec::new();
        for p in &pieces {
            match p {
                Piece::Text(t) => out.push_str(t),
                // A driver option is somebody else's text: `$$` byte for byte.
                Piece::Escape => out.push_str("$$"),
                Piece::Ref(r) if claims(r) => {
                    let Some((name, decl)) = self.meta.params.get_key_value(r.arg) else {
                        return Err(ParamError::UndeclaredRef {
                            addr: self.addr.clone(),
                            field: field.to_owned(),
                            name: r.arg.to_owned(),
                            declared: self.meta.params.keys().cloned().collect(),
                        });
                    };
                    let bound = self.addr.args.get(r.arg).map(String::as_str);
                    match bound.or(decl.default.as_ref().map(ParamValue::as_str)) {
                        Some(v) => {
                            out.push_str(v);
                            substituted.push(name.clone());
                        }
                        // A required param the address leaves unbound: a
                        // family, refused when its def is resolved. `get`
                        // returns it with the reference in place.
                        None => {
                            out.push_str(r.raw);
                            kept.push(r.raw);
                        }
                    }
                }
                Piece::Ref(r) => {
                    out.push_str(r.raw);
                    kept.push(r.raw);
                }
            }
        }

        let same = template::parse(&out).is_ok_and(|after| {
            after
                .iter()
                .filter_map(|p| match p {
                    Piece::Ref(r) => Some(r.raw),
                    _ => None,
                })
                .eq(kept.iter().copied())
        });
        if !same {
            return Err(ParamError::Retemplated {
                addr: self.addr.clone(),
                field: field.to_owned(),
                params: substituted,
            });
        }
        Ok(Some(out))
    }
}

impl ParamError {
    /// The address the refusal is about.
    pub fn addr(&self) -> &Addr {
        match self {
            ParamError::UndeclaredArg { addr, .. }
            | ParamError::InvalidValue { addr, .. }
            | ParamError::NotDeferrable { addr, .. }
            | ParamError::UndeclaredRef { addr, .. }
            | ParamError::Retemplated { addr, .. }
            | ParamError::Malformed { addr, .. } => addr,
        }
    }

    /// The hints the refusal carries, a hint that binds params in `form`.
    /// A pure function of the refusal, as [`FamilyUnbound::hints`] is: the
    /// diagnostic carries the [`BindForm::Address`] list, and `heph run`
    /// replaces it with [`BindForm::RunParam`]'s for the address it
    /// requested.
    pub fn hints(&self, form: BindForm) -> Vec<Hint> {
        match self {
            ParamError::UndeclaredArg {
                addr,
                arg,
                required,
                ..
            } => vec![
                Hint::new(
                    HintKind::Other,
                    undeclared_arg_hint(addr, arg, required, form),
                ),
                Hint::new(
                    HintKind::Other,
                    format!(
                        "for the target to take `{arg}`, declare it in its `params` and read it \
                         as `${{param:{arg}}}`"
                    ),
                ),
            ],
            ParamError::InvalidValue { .. } => vec![Hint::new(
                HintKind::ValidValues,
                "a param value is 1 to 65,536 bytes of UTF-8 with no `\"`, no control or format \
                 character, no `${`, and no leading `-`",
            )],
            ParamError::NotDeferrable { deferrable, .. } => {
                let takes = if deferrable.is_empty() {
                    "no option of this target's driver takes one".to_owned()
                } else {
                    let names: Vec<String> = deferrable.iter().map(|f| format!("`{f}`")).collect();
                    format!(
                        "the options of this target's driver that do: {}",
                        names.join(", ")
                    )
                };
                vec![Hint::new(
                    HintKind::ValidValues,
                    format!(
                        "only a driver option that takes deferred values accepts `${{param:…}}`, \
                         and never in a map key or inside another `${{…}}`; {takes}"
                    ),
                )]
            }
            ParamError::UndeclaredRef { name, .. } => vec![Hint::new(
                HintKind::Other,
                format!("declare `{name}` in the target's `params`, or reference one it declares"),
            )],
            ParamError::Retemplated { .. } => vec![Hint::new(
                HintKind::Other,
                "a value ending in `$` before a literal `{` joins into `${`; bind another value, \
                 or put text between the reference and the `{`",
            )],
            ParamError::Malformed { .. } => vec![Hint::new(
                HintKind::Other,
                "every `${` needs a closing `}`, and a literal `$` is written `$$`",
            )],
        }
    }
}

/// `err` under its diagnostic, which says it whole and what to do about it,
/// so a command prints that and not the chain it rides. The typed
/// [`ParamError`] stays on the chain for callers that match on it.
pub(crate) fn refused(err: ParamError) -> anyhow::Error {
    let mut d = Diagnostic::new(Stage::Spec, err.to_string()).with_addr(err.addr().format());
    d.restates_source = true;
    // The address form, which every reader can use; `heph run` swaps in its
    // `--param` form for the address it requested (`culprit_record`).
    d.hints = err.hints(BindForm::Address);
    anyhow::Error::new(err).context(d)
}

/// The arg of `addr` that `e` refuses, and the provider whose target refused
/// it, when `e` is the refusal of `addr`'s own args: the target that answers
/// `addr` takes no such arg (a
/// [`ParamError::UndeclaredArg`] naming this same addr). A refusal naming
/// another addr came from resolving something else, and is not this one.
///
/// What makes a listed candidate unresolvable alongside a not-found
/// (`skip_unresolvable`): a provider listing a name under args (plugin-go's
/// `build@v=…`) that another provider's target answers first, declaring no
/// such param.
pub(crate) fn refused_arg<'e>(addr: &Addr, e: &'e anyhow::Error) -> Option<(&'e str, &'e str)> {
    match hcore::hmemoizer::downcast_chain_ref::<ParamError>(e)? {
        ParamError::UndeclaredArg {
            addr: a,
            arg,
            provider,
            ..
        } if a == addr => Some((arg, &**provider)),
        _ => None,
    }
}

/// How to address `addr` without its undeclared `arg`: every required param
/// it leaves unbound, in `form`, and no optional one (an optional param is
/// not what the user is missing).
fn undeclared_arg_hint(addr: &Addr, arg: &str, required: &[ParamName], form: BindForm) -> String {
    let mut args = addr.args.clone();
    args.remove(arg);
    let bare = Addr::new(addr.package.clone(), addr.name.clone(), args);
    let formatted = bare.format();
    let mut out = String::from("without it, ");
    match form {
        BindForm::Address => {
            out.push_str("address it as: ");
            out.push_str(&formatted);
            for (i, name) in required.iter().enumerate() {
                out.push(if i == 0 && bare.args.is_empty() {
                    '@'
                } else {
                    ','
                });
                out.push_str(name.as_str());
                out.push_str("=<value>");
            }
        }
        BindForm::RunParam => {
            out.push_str("run it with: heph run");
            for name in required {
                out.push_str(" --param ");
                out.push_str(name.as_str());
                out.push_str("=<value>");
            }
            out.push(' ');
            out.push_str(&formatted);
        }
    }
    out
}

/// `addr`'s [`FamilyUnbound`] refusal when `meta` makes it a family `addr`
/// does not bind (I2): the typed refusal under its diagnostic, which says it
/// whole and how to give it a value. `None` for every other target.
pub(crate) fn family_unbound(addr: &Addr, meta: Option<&TargetMeta>) -> Option<anyhow::Error> {
    let meta = meta?;
    let missing = meta.unbound_params(addr);
    if missing.is_empty() {
        return None;
    }
    // Root-relative, as `heph inspect file` takes a path: an attach entry
    // is relative to the declaring package.
    let pkg = addr.package.as_str();
    let rooted = |p: &str| {
        if pkg.is_empty() {
            p.to_owned()
        } else {
            format!("{pkg}/{p}")
        }
    };
    let example = meta
        .attach
        .iter()
        .flat_map(|e| e.files())
        .find(|g| g.is_literal())
        .map(|g| rooted(g.as_str()));
    let refusal = FamilyUnbound {
        addr: addr.clone(),
        missing,
        attach: meta.attach_hint().iter().map(|p| rooted(p)).collect(),
        example,
    };
    let mut d = Diagnostic::new(Stage::Spec, refusal.to_string()).with_addr(addr.format());
    d.restates_source = true;
    // The address form: the one this refusal's every reader can use. `heph
    // run` swaps in its `--param` form for the address it requested.
    d.hints = refusal.hints(BindForm::Address);
    Some(anyhow::Error::new(refusal).context(d))
}

/// The typed refusal `e` is, as a `T`: on its chain, or kept on the
/// [`TargetFailure`] a `result` hands its caller in place of the chain
/// (D7b). Never read from text.
pub fn refusal<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> Option<&T> {
    hcore::hmemoizer::find::<T>(e)
        .or_else(|| hcore::hmemoizer::find::<TargetFailure>(e).and_then(|tf| tf.refusal::<T>()))
}

/// The refusal a caller matches on that `e` is, to keep on its recorded
/// [`TargetFailure`]: a [`FamilyUnbound`] or a [`ParamError`].
pub(crate) fn kept_refusal(
    e: &anyhow::Error,
) -> Option<std::sync::Arc<dyn std::error::Error + Send + Sync>> {
    if let Some(f) = hcore::hmemoizer::find::<FamilyUnbound>(e) {
        return Some(std::sync::Arc::new(f.clone()));
    }
    if let Some(p) = hcore::hmemoizer::find::<ParamError>(e) {
        return Some(std::sync::Arc::new(p.clone()));
    }
    hcore::hmemoizer::find::<TargetFailure>(e).and_then(TargetFailure::refusal_arc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::htvalue::signature::ParamType;
    use hplugin::driver::DriverField;
    use hplugin::provider::MetaDecl;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// [`super::apply`] for a provider with no address args.
    fn apply(
        spec: TargetSpec,
        meta: Option<&TargetMeta>,
        schema: impl FnOnce(&str) -> Option<DriverSchema>,
    ) -> Result<TargetSpec, ParamError> {
        super::apply(spec, meta, "static", &[], schema)
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_owned())
    }

    fn spec(addr: &str, config: &[(&str, Value)]) -> TargetSpec {
        TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
            driver: "d".to_owned(),
            config: config
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
            labels: Vec::new(),
            transitive: Default::default(),
            approval: Default::default(),
            source: None,
        }
    }

    fn meta(params: &[(&str, Option<&str>)]) -> TargetMeta {
        TargetMeta::check(&MetaDecl {
            params: params
                .iter()
                .map(|(n, d)| ((*n).to_owned(), d.map(str::to_owned)))
                .collect(),
            ..MetaDecl::default()
        })
        .expect("valid meta")
        .meta
        .expect("declares params")
    }

    /// `run` and `env` take a param; `deps` and `out` do not.
    fn schema(_driver: &str) -> Option<DriverSchema> {
        let f = |name: &str, deferred| DriverField {
            deferred,
            ..DriverField::new(name, ParamType::String, "", false)
        };
        Some(DriverSchema {
            fields: vec![
                f("run", true),
                f("env", true),
                f("deps", false),
                f("out", false),
            ],
            accepts_deferred: false,
        })
    }

    fn run_of(spec: &TargetSpec) -> &Value {
        spec.config.get("run").expect("run")
    }

    /// No params: no walk, no schema, and the config is the provider's own
    /// allocation, moved rather than cloned.
    #[test]
    fn get_without_params_returns_shared_config() {
        let sp = spec(
            "//p:t",
            &[
                ("run", s("echo ${param:offset}")),
                ("deps", s("${param:x}")),
            ],
        );
        let before = std::ptr::from_ref(run_of(&sp));
        let asked = AtomicUsize::new(0);
        let schema = |_: &str| {
            asked.fetch_add(1, Ordering::SeqCst);
            None
        };
        let out = apply(sp, None, schema).expect("no params, no check");
        assert!(std::ptr::eq(before, run_of(&out)), "config was copied");
        assert_eq!(run_of(&out), &s("echo ${param:offset}"));
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        // A meta without params (a doc only) is the same.
        let doc_only = TargetMeta::check(&MetaDecl {
            doc: Some("Title".to_owned()),
            ..MetaDecl::default()
        })
        .expect("valid")
        .meta
        .expect("a doc");
        let sp = spec("//p:t", &[("run", s("${param:offset}"))]);
        let before = std::ptr::from_ref(run_of(&sp));
        let out = apply(sp, Some(&doc_only), |_| None).expect("no params");
        assert!(std::ptr::eq(before, run_of(&out)));
    }

    /// A target with no params takes only its address args, any other arg
    /// is refused: its provider's with no meta and with a meta that declares
    /// only a doc, and its own with one that names them.
    #[test]
    fn no_params_refuses_any_arg() {
        let doc_only = TargetMeta::check(&MetaDecl {
            doc: Some("Title".to_owned()),
            ..MetaDecl::default()
        })
        .expect("valid")
        .meta
        .expect("a doc");
        let own = TargetMeta::check(&MetaDecl {
            doc: Some("Title".to_owned()),
            address_args: Some(vec!["f".to_owned(), "v".to_owned()]),
            ..MetaDecl::default()
        })
        .expect("valid")
        .meta
        .expect("own args");
        let provider: &[Box<str>] = &["f".into()];
        for meta in [None, Some(&doc_only), Some(&own)] {
            let err = super::apply(spec("//p:t@goos=linux", &[]), meta, "go", provider, schema)
                .err()
                .expect("an arg on a target without params");
            match &err {
                ParamError::UndeclaredArg {
                    arg,
                    declared,
                    provider: answered_by,
                    provider_args,
                    required,
                    ..
                } => {
                    assert_eq!(arg, "goos");
                    assert_eq!(&**answered_by, "go");
                    assert!(declared.is_empty(), "{declared:?}");
                    assert!(required.is_empty(), "{required:?}");
                    let want: &[&str] = if meta.is_some_and(|m| m.address_args.is_some()) {
                        &["f", "v"]
                    } else {
                        &["f"]
                    };
                    assert_eq!(provider_args, want);
                }
                other => panic!("{other:?}"),
            }
            super::apply(spec("//p:t@f=x", &[]), meta, "go", provider, schema)
                .expect("the provider's own arg");
        }
        super::apply(spec("//p:t@v=x", &[]), Some(&own), "go", provider, schema)
            .expect("the target's own arg");
        super::apply(spec("//p:t@v=x", &[]), None, "go", provider, schema)
            .err()
            .expect("not the provider's");

        let err = apply(spec("//p:t@x=1", &[]), None, schema)
            .err()
            .expect("no params, no provider args");
        assert_eq!(
            err.to_string(),
            "//p:t@x=1: `x` is not an arg of this target; it takes no args"
        );
    }

    /// Params with no reference in the config: checked, not walked, and the
    /// schema is never built.
    #[test]
    fn params_without_references_never_ask_the_schema() {
        let m = meta(&[("port", Some("1"))]);
        let sp = spec("//p:t@port=2", &[("run", s("echo ${OUT}"))]);
        let before = std::ptr::from_ref(run_of(&sp));
        let out = apply(sp, Some(&m), |_| panic!("schema built for nothing")).expect("ok");
        assert!(std::ptr::eq(before, run_of(&out)));
    }

    #[test]
    fn substitutes_bound_then_default_and_leaves_other_text() {
        let m = meta(&[("port", Some("2345")), ("name", Some("x"))]);
        let cfg = [
            (
                "run",
                Value::List(vec![
                    s("serve --port=${param:port} ${param:0:3} $$ ${OUT}"),
                    s("${param:name}"),
                ]),
            ),
            (
                "env",
                Value::Map([("PORT".to_owned(), s("${param:port}"))].into()),
            ),
        ];
        let out = apply(spec(r#"//p:t@name="a|b c""#, &cfg), Some(&m), schema).expect("ok");
        assert_eq!(
            run_of(&out),
            &Value::List(vec![
                s("serve --port=2345 ${param:0:3} $$ ${OUT}"),
                s("a|b c"),
            ])
        );
        assert_eq!(
            out.config.get("env"),
            Some(&Value::Map([("PORT".to_owned(), s("2345"))].into()))
        );
    }

    /// A required param left unbound keeps its reference: `get` returns a
    /// family as it is, and its def is refused later.
    #[test]
    fn an_unbound_required_param_keeps_its_reference() {
        let m = meta(&[("test", None)]);
        let out = apply(
            spec("//p:t", &[("run", s("go test -run ${param:test}"))]),
            Some(&m),
            schema,
        )
        .expect("ok");
        assert_eq!(run_of(&out), &s("go test -run ${param:test}"));
    }

    #[test]
    fn params_declared_only() {
        let m = meta(&[("port", Some("1"))]);
        let err = apply(spec("//p:t@goos=linux", &[]), Some(&m), schema)
            .err()
            .expect("undeclared");
        assert!(
            matches!(&err, ParamError::UndeclaredArg { arg, declared, .. }
                if arg == "goos" && declared.iter().map(ParamName::as_str).eq(["port"])),
            "{err:?}"
        );

        // An address arg the target names as its own is accepted beside its
        // params.
        let own = TargetMeta::check(&MetaDecl {
            params: vec![("port".to_owned(), Some("1".to_owned()))],
            address_args: Some(vec!["v".to_owned()]),
            ..MetaDecl::default()
        })
        .expect("valid")
        .meta
        .expect("params");
        apply(spec("//p:t@v=x,port=2", &[]), Some(&own), schema).expect("an own arg");
    }

    /// An arg the provider declares as its own is accepted on any of its
    /// targets; any other is refused, and the refusal names both kinds.
    #[test]
    fn provider_address_args_accepted() {
        let provider: &[Box<str>] = &["f".into(), "v".into()];
        let params = meta(&[("port", Some("1"))]);
        for addr in ["//p:t@f=x", "//p:t@v=x,f=y", "//p:t@f=a,port=2"] {
            super::apply(spec(addr, &[]), Some(&params), "go", provider, schema).expect(addr);
        }
        let err = super::apply(
            spec("//p:t@x=1", &[]),
            Some(&params),
            "go",
            provider,
            schema,
        )
        .err()
        .expect("undeclared");
        match &err {
            ParamError::UndeclaredArg {
                arg,
                declared,
                provider_args,
                ..
            } => {
                assert_eq!(arg, "x");
                assert!(declared.iter().map(ParamName::as_str).eq(["port"]));
                assert_eq!(provider_args, &["f", "v"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "//p:t@x=1: `x` is not an arg of this target; it takes only its params `port` \
             and its provider's args `f`, `v`"
        );
    }

    /// The spec's adversarial table, through an address arg.
    #[test]
    fn param_value_rules_refused_at_get() {
        use hmodel::htaddr::ParamValueRule as R;
        let m = meta(&[("v", Some("1"))]);
        let long = "a".repeat(65_537);
        for (value, rule) in [
            ("\u{7}", R::ControlOrFormat),
            ("\u{202e}", R::ControlOrFormat),
            (long.as_str(), R::TooLong),
            ("${src://x:y}", R::TemplateOpen),
            ("${param:z}", R::TemplateOpen),
            ("${resource:cpu}", R::TemplateOpen),
            ("-k foo", R::LeadingDash),
            ("--rootdir=/", R::LeadingDash),
            ("", R::Empty),
        ] {
            let mut sp = spec("//p:t", &[("run", s("${param:v}"))]);
            sp.addr = Addr::new(
                sp.addr.package.clone(),
                sp.addr.name.clone(),
                [("v".to_owned(), value.to_owned())].into(),
            );
            let err = apply(sp, Some(&m), schema).err().expect(value);
            assert!(
                matches!(&err, ParamError::InvalidValue { error, .. } if error.rule == rule),
                "{value:?}: {err:?}"
            );
        }
        for value in ["a\\b", "a,b", "a b", "a|b", "a@b", "a=b"] {
            let mut sp = spec("//p:t", &[("run", s("${param:v}"))]);
            sp.addr = Addr::new(
                sp.addr.package.clone(),
                sp.addr.name.clone(),
                [("v".to_owned(), value.to_owned())].into(),
            );
            let out = apply(sp, Some(&m), schema).expect(value);
            assert_eq!(run_of(&out), &s(value));
        }
    }

    #[test]
    fn param_ref_only_in_deferrable_fields() {
        let m = meta(&[("x", Some("1"))]);
        for (field, v) in [
            ("deps", s("//a:${param:x}")),
            ("out", Value::List(vec![s("${param:x}.txt")])),
            ("runner", s("//r:${param:x}")),
            ("unknown", s("${param:x}")),
        ] {
            let err = apply(spec("//p:t", &[(field, v)]), Some(&m), schema)
                .err()
                .expect(field);
            assert!(
                matches!(&err, ParamError::NotDeferrable { field: f, reference, .. }
                    if f.starts_with(field) && reference == "${param:x}"),
                "{field}: {err:?}"
            );
        }
        // An unknown driver has no deferrable field.
        let err = apply(spec("//p:t", &[("run", s("${param:x}"))]), Some(&m), |_| {
            None
        })
        .err()
        .expect("no schema");
        assert!(matches!(err, ParamError::NotDeferrable { .. }));
        // A map key, and a reference nested inside another, are refused in a
        // deferrable field too.
        for v in [
            Value::Map([("${param:x}".to_owned(), s("v"))].into()),
            s("${src://a:b@v=${param:x}}"),
            s("${FOO:-${param:x}}"),
        ] {
            let err = apply(spec("//p:t", &[("env", v.clone())]), Some(&m), schema)
                .err()
                .expect("not substituted");
            assert!(
                matches!(err, ParamError::NotDeferrable { .. }),
                "{v:?}: {err:?}"
            );
        }
    }

    /// A refusal rides under its diagnostic: the headline is the refusal,
    /// said once, and `NotDeferrable`'s hint names the driver's options that
    /// do take a `${param:…}`, sorted.
    #[test]
    fn refused_carries_a_diagnostic_with_hints() {
        let m = meta(&[("x", Some("1"))]);
        let err = apply(
            spec("//p:t", &[("deps", s("//a:${param:x}"))]),
            Some(&m),
            schema,
        )
        .err()
        .expect("refused");
        assert!(
            matches!(&err, ParamError::NotDeferrable { deferrable, .. }
                if deferrable == &["env".to_owned(), "run".to_owned()]),
            "{err:?}"
        );
        let e = refused(err.clone());
        assert_eq!(hcore::hmemoizer::find::<ParamError>(&e), Some(&err));
        let d = hplugin::diagnostic::find_diagnostic(&e).expect("diagnostic");
        assert_eq!(d.message, err.to_string());
        assert!(d.restates_source);
        assert!(
            d.hints.iter().any(|h| h.text.ends_with("do: `env`, `run`")),
            "{:?}",
            d.hints
        );

        let mut sp = spec("//p:t", &[]);
        sp.addr = Addr::new(
            sp.addr.package.clone(),
            sp.addr.name.clone(),
            [("goos".to_owned(), "linux".to_owned())].into(),
        );
        let e = refused(apply(sp, Some(&m), schema).err().expect("undeclared"));
        let d = hplugin::diagnostic::find_diagnostic(&e).expect("diagnostic");
        assert!(
            // The diagnostic carries the address form.
            d.hints
                .iter()
                .any(|h| h.text.ends_with("without it, address it as: //p:t")),
            "{:?}",
            d.hints
        );
    }

    /// An undeclared arg's hint is the whole address (or `heph run` command)
    /// that runs the target: every required param the address leaves
    /// unbound, and never an optional one, which sorts first here (board r1
    /// product-vision 3).
    #[test]
    fn undeclared_arg_hint_names_the_required_params() {
        let m = meta(&[("count", Some("1")), ("r1", None), ("r2", None)]);
        let hint = |addr: &str, form| {
            let err = apply(spec(addr, &[]), Some(&m), schema).err().expect(addr);
            err.hints(form)
                .into_iter()
                .map(|h| h.text)
                .collect::<Vec<_>>()
        };
        let hints = hint("//p:t@nosuch=1", BindForm::RunParam);
        assert!(
            hints
                .iter()
                .any(|h| h.ends_with(": heph run --param r1=<value> --param r2=<value> //p:t")),
            "{hints:?}"
        );
        assert!(!hints.iter().any(|h| h.contains("count")), "{hints:?}");
        let hints = hint("//p:t@nosuch=1", BindForm::Address);
        assert!(
            hints
                .iter()
                .any(|h| h.ends_with(": //p:t@r1=<value>,r2=<value>")),
            "{hints:?}"
        );
        assert!(!hints.iter().any(|h| h.contains("count")), "{hints:?}");

        // A required param the address binds is not asked for again.
        let hints = hint("//p:t@nosuch=1,r2=b", BindForm::RunParam);
        assert!(
            hints
                .iter()
                .any(|h| h.ends_with(": heph run --param r1=<value> //p:t@r2=b")),
            "{hints:?}"
        );
        let hints = hint("//p:t@nosuch=1,r2=b", BindForm::Address);
        assert!(
            hints.iter().any(|h| h.ends_with(": //p:t@r2=b,r1=<value>")),
            "{hints:?}"
        );

        let err = apply(spec("//p:t@nosuch=1", &[]), Some(&m), schema)
            .err()
            .expect("undeclared");
        assert!(
            matches!(&err, ParamError::UndeclaredArg { required, .. }
                if required.iter().map(ParamName::as_str).eq(["r1", "r2"])),
            "{err:?}"
        );
    }

    #[test]
    fn param_undeclared_reference() {
        let m = meta(&[("x", Some("1"))]);
        let err = apply(
            spec("//p:t", &[("run", s("${param:nope}"))]),
            Some(&m),
            schema,
        )
        .err()
        .expect("undeclared");
        assert!(
            matches!(&err, ParamError::UndeclaredRef { name, .. } if name == "nope"),
            "{err:?}"
        );
    }

    /// Two values that each hold no `${` can still join one: `a$` before a
    /// literal `{…}`, or before a value starting with `{`.
    #[test]
    fn param_value_never_retemplated() {
        let m = meta(&[("a", Some("x$")), ("b", Some("{read://p:q}"))]);
        for run in ["${param:a}{read://p:q}", "${param:a}${param:b}"] {
            let err = apply(spec("//p:t", &[("run", s(run))]), Some(&m), schema)
                .err()
                .expect(run);
            assert!(
                matches!(err, ParamError::Retemplated { .. }),
                "{run}: {err:?}"
            );
        }
        // Apart, the same values are inserted verbatim.
        let out = apply(
            spec("//p:t", &[("run", s("${param:a} ${param:b}"))]),
            Some(&m),
            schema,
        )
        .expect("ok");
        assert_eq!(run_of(&out), &s("x$ {read://p:q}"));
    }

    #[test]
    fn claimed_in_finds_only_well_formed_names() {
        assert_eq!(claimed_in("a ${param:0:3} ${param:x}"), Some("${param:x}"));
        assert_eq!(claimed_in("${param:-x} ${param:X}"), None);
        assert_eq!(claimed_in("${param:"), None);
    }
}
