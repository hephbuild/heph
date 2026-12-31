//! The `rename` option, in its two forms:
//!
//! ```python
//! rename = "bin/myserver"                        # the one file left goes here
//! rename = {"app/build/out/server": "bin/srv"}   # these exact paths go here
//! ```

use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;

use crate::htspec::FromSpecValue;

/// Where `rename` puts files. The string form needs no emitted path, so it
/// keeps working when the dep writes elsewhere; the dict form names each.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) enum Rename {
    #[default]
    None,
    /// Destination of the one file that is left.
    Sole(String),
    /// Emitted path → destination. Ordered: it is hashed.
    Exact(std::collections::BTreeMap<String, String>),
}

impl FromSpecValue for Rename {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        // Hand-parsed, so the shared decoder's refusal of a deferred value does
        // not run here, and a `rename` decides which path a file gets: each
        // string is checked by itself.
        crate::htspec::reject_deferred_value(v)?;
        match v {
            // What an argument left out of a function call arrives as.
            Value::Null() => Ok(Rename::None),
            Value::Map(m) if m.is_empty() => Ok(Rename::None),
            Value::String(s) => {
                crate::htspec::reject_deferred_reference(s)?;
                Ok(Rename::Sole(s.clone()))
            }
            Value::Map(m) => {
                let mut out = std::collections::BTreeMap::new();
                for (k, val) in m {
                    crate::htspec::reject_deferred_value(val)?;
                    let Value::String(dst) = val else {
                        anyhow::bail!("`rename` dict values must be strings; key '{k}' is not");
                    };
                    crate::htspec::reject_deferred_reference(k)?;
                    crate::htspec::reject_deferred_reference(dst)?;
                    out.insert(k.clone(), dst.clone());
                }
                Ok(Rename::Exact(out))
            }
            _ => anyhow::bail!(
                "`rename` must be a string (the destination for the single selected \
                 output) or a dict of exact source path -> destination"
            ),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::map(ParamType::String)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn parse(v: Value) -> anyhow::Result<Rename> {
        Rename::from_spec_value(&v)
    }

    /// A `rename` decides *which* emitted path goes where. It is a selector and
    /// not a value, so it may never carry a deferred reference.
    #[test]
    fn a_deferred_reference_is_refused_in_either_form() {
        let reference = Value::String("${read://a:b}".into());
        let split = Value::Template(Box::new(
            hcore::references::Template::of("${read://a:b}").expect("splits"),
        ));
        let dict = |v: &Value| Value::Map([("src".to_string(), v.clone())].into());
        for form in [dict(&reference), dict(&split), reference, split] {
            let err = parse(form).expect_err("refused");
            assert!(format!("{err:#}").contains("deferred value"), "{err:#}");
        }
    }

    #[test]
    fn string_form_parses_as_sole() {
        assert_eq!(
            parse(Value::String("bin/myserver".into())).unwrap(),
            Rename::Sole("bin/myserver".into())
        );
    }

    #[test]
    fn dict_form_parses_as_exact() {
        let v = Value::Map(
            [("a/x".to_string(), Value::String("out/x".into()))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            parse(v).unwrap(),
            Rename::Exact(BTreeMap::from([("a/x".to_string(), "out/x".to_string())]))
        );
    }

    #[test]
    fn empty_dict_is_no_rename() {
        assert_eq!(parse(Value::Map(Default::default())).unwrap(), Rename::None);
    }

    #[test]
    fn non_string_dict_value_names_the_offending_key() {
        let v = Value::Map(
            [("a/x".to_string(), Value::Bool(true))]
                .into_iter()
                .collect(),
        );
        let err = parse(v).expect_err("must reject a non-string destination");
        assert!(format!("{err:#}").contains("a/x"));
    }

    #[test]
    fn other_shapes_are_rejected() {
        for shape in [Value::Bool(true), Value::List(vec![])] {
            parse(shape).expect_err("neither a string nor a dict");
        }
    }

    /// The schema drives LSP completion, so it must advertise both forms.
    #[test]
    fn param_type_is_the_union_of_both_forms() {
        assert_eq!(
            Rename::spec_param_type(),
            ParamType::union(vec![ParamType::String, ParamType::map(ParamType::String)])
        );
    }
}
