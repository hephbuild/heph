//! `${param:<name>}` in a target's driver config: which text is heph's, and
//! what a field that takes no deferred value refuses.
//!
//! A field may hold a reference only when its
//! [`DriverField::deferred`](crate::driver::DriverField::deferred) says so.
//! Anywhere else a value could choose an edge, an output or a runner.
//!
//! Two checks share this rule. The engine checks after `get`, for every
//! provider. plugin-buildfile checks at evaluation, which gives a BUILD file
//! the error with its location.

use hcore::htvalue::Value;
use hcore::template::{self, Piece, Ref};
use hmodel::htaddr::ParamName;

/// The kind `${param:<name>}` is written with.
pub const PARAM_KIND: &str = "param";

/// What every claimed reference starts with: the cheap pre-scan.
pub const PARAM_OPEN: &str = "${param:";

/// Whether any string under `v`, map keys included, holds `${param:`.
pub fn mentions(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains(PARAM_OPEN),
        Value::Template(t) => t.text().contains(PARAM_OPEN),
        Value::List(items) => items.iter().any(mentions),
        Value::Map(m) => m.iter().any(|(k, v)| k.contains(PARAM_OPEN) || mentions(v)),
        _ => false,
    }
}

/// Whether `r` is heph's: `${param:<name>}` with a well-formed name. Any other
/// spelling (`${param:0:3}`, `${param:-x}`) is somebody else's text.
pub fn claims(r: &Ref<'_>) -> bool {
    r.kind == Some(PARAM_KIND) && ParamName::is_valid(r.arg)
}

/// The first `${param:<name>}` anywhere in `s`, nested inside another `${…}`
/// or not, by its text: for the places nothing is substituted (a map key, the
/// inside of another reference).
pub fn claimed_in(s: &str) -> Option<&str> {
    let mut rest = s;
    while let Some(at) = rest.find(PARAM_OPEN) {
        let from = rest.get(at..).unwrap_or_default();
        let body = from.get(PARAM_OPEN.len()..).unwrap_or_default();
        if let Some(end) = body.find('}')
            && ParamName::is_valid(body.get(..end).unwrap_or_default())
        {
            return from.get(..PARAM_OPEN.len() + end + 1);
        }
        rest = body;
    }
    None
}

/// A claimed reference inside a reference heph does not claim, refused in
/// every field: `${src://p:t@x=${param:v}}` would let a value choose an edge,
/// and `${A:-${param:v}}` would reach the driver unsubstituted.
pub fn nested_claim<'a>(pieces: &[Piece<'a>]) -> Option<&'a str> {
    pieces.iter().find_map(|p| match p {
        Piece::Ref(r) if !claims(r) => r.raw.get(2..).and_then(claimed_in),
        _ => None,
    })
}

/// The first reference `v` holds that a field taking no deferred value
/// refuses, as `(where, reference)`; `path` names the field, and an item
/// under it is `path[i]` or `path.key`. A map key is shape wherever it
/// holds one. A string that does not parse as a template (an unterminated
/// `${`) is somebody else's text and refuses nothing. `None` leaves `v` as it
/// is: a field like that has nothing substituted.
pub fn refused_outside_deferrable(v: &Value, path: &str) -> Option<(String, String)> {
    match v {
        Value::String(s) if s.contains(PARAM_OPEN) => {
            let pieces = template::parse(s).ok()?;
            nested_claim(&pieces)
                .or_else(|| {
                    pieces.iter().find_map(|p| match p {
                        Piece::Ref(r) if claims(r) => Some(r.raw),
                        _ => None,
                    })
                })
                .map(|r| (path.to_owned(), r.to_owned()))
        }
        Value::List(items) => items.iter().enumerate().find_map(|(i, item)| {
            mentions(item)
                .then(|| refused_outside_deferrable(item, &format!("{path}[{i}]")))
                .flatten()
        }),
        Value::Map(m) => {
            // Sorted, so which of two is reported never depends on hash order.
            let mut keys: Vec<&String> = m
                .iter()
                .filter(|(k, v)| k.contains(PARAM_OPEN) || mentions(v))
                .map(|(k, _)| k)
                .collect();
            keys.sort_unstable();
            keys.into_iter().find_map(|k| {
                let at = format!("{path}.{k}");
                if let Some(r) = claimed_in(k) {
                    return Some((at, r.to_owned()));
                }
                m.get(k)
                    .and_then(|item| refused_outside_deferrable(item, &at))
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Value {
        Value::String(v.to_owned())
    }

    /// What a field taking no deferred value refuses, and what it leaves to
    /// its driver: bash's `${param:offset}`, an unterminated `${`, a string
    /// with no reference.
    #[test]
    fn refused_outside_deferrable_cases() {
        let refused = |v: &Value| refused_outside_deferrable(v, "f");
        assert_eq!(
            refused(&s("a ${param:x} b")),
            Some(("f".to_owned(), "${param:x}".to_owned()))
        );
        assert_eq!(
            refused(&s("${src://p:t@v=${param:x}}")),
            Some(("f".to_owned(), "${param:x}".to_owned()))
        );
        assert_eq!(
            refused(&Value::List(vec![s("ok"), s("${param:y}")])),
            Some(("f[1]".to_owned(), "${param:y}".to_owned()))
        );
        let m = |k: &str, v: Value| Value::Map([(k.to_owned(), v)].into_iter().collect());
        assert_eq!(
            refused(&m("${param:k}", s("v"))),
            Some(("f.${param:k}".to_owned(), "${param:k}".to_owned()))
        );
        assert_eq!(
            refused(&m("K", s("${param:v}"))),
            Some(("f.K".to_owned(), "${param:v}".to_owned()))
        );
        for left in [
            "${param:0:3}",
            "${param:-x}",
            "echo ${param:x",
            "plain",
            "$${param:x}",
        ] {
            assert_eq!(refused(&s(left)), None, "{left}");
        }
    }
}
