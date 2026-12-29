//! Config values, heph's references in them, and the types and schemas that
//! describe them (`value.proto`, and `ParamType` and `Schema` of
//! `common.proto`).

use super::{each, known, missing, once, required, required_enum, required_msg, unless_empty};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{ParamType, StructField};
use hcore::references::{Part, Reference, ReferenceKind, Template};
use hplugin::config::Options;
use hplugin::driver::{DriverField, DriverSchema};
use hplugin::provider::{StateField, StateSchema};
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;

/// Whether the place a value goes to, or came from, is one of those where the
/// schema allows a `Value.template`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Templates {
    /// The config of a target that heph sends to `driver.parse`, the config of
    /// a presenter, and the `env` and `files` of a `CheckRequest`.
    Allowed,
    /// Anywhere else. A template there fails the call, on either side.
    Refused,
}

const TEMPLATE_ELSEWHERE: &str =
    "Value.template is set, and a split reference of heph's has no place here";

pub fn value_to_pb(v: &Value, templates: Templates) -> anyhow::Result<pb::Value> {
    use pb::value::Kind;
    let kind = match v {
        Value::String(s) => Kind::StringVal(s.clone()),
        Value::Bool(b) => Kind::BoolVal(*b),
        Value::Float(f) => Kind::FloatVal(*f),
        Value::Int(i) => Kind::IntVal(*i),
        Value::Uint(u) => Kind::UintVal(*u),
        Value::Null() => Kind::from(pb::NullValue {
            __buffa_unknown_fields: Default::default(),
        }),
        Value::Map(m) => Kind::from(pb::MapValue {
            entries: values_to_pb(m, "MapValue.entries", templates)?,
            __buffa_unknown_fields: Default::default(),
        }),
        Value::List(l) => Kind::from(pb::ListValue {
            items: each(l, "ListValue.items", |v| value_to_pb(v, templates))?,
            __buffa_unknown_fields: Default::default(),
        }),
        Value::Template(t) => match templates {
            Templates::Allowed => Kind::from(template_to_pb(t)),
            Templates::Refused => bail!(TEMPLATE_ELSEWHERE),
        },
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a value of a kind that this plugin does not know"),
    };
    Ok(pb::Value {
        kind: Some(kind),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn value_from_pb(v: pb::Value, templates: Templates) -> anyhow::Result<Value> {
    use pb::value::Kind;
    let pb::Value {
        kind,
        __buffa_unknown_fields: _,
    } = v;
    Ok(match required(kind, "Value.kind")? {
        Kind::StringVal(s) => Value::String(s),
        Kind::BoolVal(b) => Value::Bool(b),
        Kind::FloatVal(f) => Value::Float(f),
        Kind::IntVal(i) => Value::Int(i),
        Kind::UintVal(u) => Value::Uint(u),
        Kind::NullVal(_) => Value::Null(),
        Kind::MapVal(m) => Value::Map(values_from_pb(m.entries, "MapValue.entries", templates)?),
        Kind::ListVal(l) => Value::List(each(l.items, "ListValue.items", |v| {
            value_from_pb(v, templates)
        })?),
        Kind::Template(t) => match templates {
            Templates::Allowed => Value::Template(Box::new(template_from_pb(*t)?)),
            Templates::Refused => bail!(TEMPLATE_ELSEWHERE),
        },
    })
}

/// A `map<string, Value>`, sorted by its keys whatever order `map` has. An
/// error names the key it is about.
pub fn values_to_pb<'a, C: FromIterator<(String, pb::Value)>>(
    map: impl IntoIterator<Item = (&'a String, &'a Value)>,
    field: &'static str,
    templates: Templates,
) -> anyhow::Result<C> {
    map.into_iter()
        .map(|(k, v)| {
            let v = value_to_pb(v, templates).with_context(|| format!("{field}[{k:?}]"))?;
            Ok((k.clone(), v))
        })
        .collect()
}

pub fn values_from_pb<C: FromIterator<(String, Value)>>(
    map: impl IntoIterator<Item = (String, pb::Value)>,
    field: &'static str,
    templates: Templates,
) -> anyhow::Result<C> {
    map.into_iter()
        .map(|(k, v)| {
            let v = value_from_pb(v, templates).with_context(|| format!("{field}[{k:?}]"))?;
            Ok((k, v))
        })
        .collect()
}

// ---- Options ----

/// What a user wrote in YAML. A tag is left out, since the schema has no place
/// for one. A key that is no string becomes the YAML it is written as, its line
/// break included: `1: x` has the key `"1\n"`. An error names no value, which
/// may be secret.
pub fn yaml_to_pb(yaml: &Yaml) -> anyhow::Result<pb::Value> {
    use pb::value::Kind;
    let kind = match yaml {
        Yaml::Null => Kind::from(pb::NullValue {
            __buffa_unknown_fields: Default::default(),
        }),
        Yaml::Bool(b) => Kind::BoolVal(*b),
        Yaml::Number(n) => {
            if let Some(i) = n.as_i64() {
                Kind::IntVal(i)
            } else if let Some(u) = n.as_u64() {
                Kind::UintVal(u)
            } else {
                Kind::FloatVal(
                    n.as_f64()
                        .context("a number is neither 64 bits nor a double")?,
                )
            }
        }
        Yaml::String(s) => Kind::StringVal(s.clone()),
        Yaml::Sequence(items) => Kind::from(pb::ListValue {
            items: each(items, "ListValue.items", yaml_to_pb)?,
            __buffa_unknown_fields: Default::default(),
        }),
        Yaml::Mapping(entries) => Kind::from(pb::MapValue {
            entries: yamls_to_pb(
                entries.iter().map(|(k, v)| Ok((yaml_key(k)?, v))),
                "MapValue.entries",
            )?,
            __buffa_unknown_fields: Default::default(),
        }),
        Yaml::Tagged(tagged) => return yaml_to_pb(&tagged.value),
    };
    Ok(pb::Value {
        kind: Some(kind),
        __buffa_unknown_fields: Default::default(),
    })
}

fn yaml_key(key: &Yaml) -> anyhow::Result<String> {
    match key {
        Yaml::String(s) => Ok(s.clone()),
        Yaml::Null
        | Yaml::Bool(_)
        | Yaml::Number(_)
        | Yaml::Sequence(_)
        | Yaml::Mapping(_)
        | Yaml::Tagged(_) => serde_yaml::to_string(key).context("writing a key that is no string"),
    }
}

/// The value as the reader of a configuration has it. A mapping comes sorted by
/// its keys.
pub fn yaml_from_pb(v: pb::Value) -> anyhow::Result<Yaml> {
    use pb::value::Kind;
    let pb::Value {
        kind,
        __buffa_unknown_fields: _,
    } = v;
    Ok(match required(kind, "Value.kind")? {
        Kind::StringVal(s) => Yaml::String(s),
        Kind::BoolVal(b) => Yaml::Bool(b),
        Kind::FloatVal(f) => Yaml::Number(f.into()),
        Kind::IntVal(i) => Yaml::Number(i.into()),
        Kind::UintVal(u) => Yaml::Number(u.into()),
        Kind::NullVal(_) => Yaml::Null,
        Kind::ListVal(l) => Yaml::Sequence(each(l.items, "ListValue.items", yaml_from_pb)?),
        Kind::MapVal(m) => {
            let entries = options_from_pb(m.entries, "MapValue.entries")?;
            Yaml::Mapping(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
        }
        Kind::Template(_) => bail!(TEMPLATE_ELSEWHERE),
    })
}

/// A plugin's `options:`, each by [`yaml_to_pb`]. An error names the key it is
/// about.
pub fn options_to_pb(
    options: &Options,
    field: &'static str,
) -> anyhow::Result<BTreeMap<String, pb::Value>> {
    yamls_to_pb(options.iter().map(|(k, v)| Ok((k.clone(), v))), field)
}

fn yamls_to_pb<'a>(
    entries: impl Iterator<Item = anyhow::Result<(String, &'a Yaml)>>,
    field: &'static str,
) -> anyhow::Result<BTreeMap<String, pb::Value>> {
    entries
        .map(|entry| {
            let (k, v) = entry.context(field)?;
            let v = yaml_to_pb(v).with_context(|| format!("{field}[{k:?}]"))?;
            Ok((k, v))
        })
        .collect()
}

/// Each by [`yaml_from_pb`].
pub fn options_from_pb(
    map: BTreeMap<String, pb::Value>,
    field: &'static str,
) -> anyhow::Result<Options> {
    map.into_iter()
        .map(|(k, v)| {
            let v = yaml_from_pb(v).with_context(|| format!("{field}[{k:?}]"))?;
            Ok((k, v))
        })
        .collect()
}

// ---- Templates ----

pub fn template_to_pb(t: &Template) -> pb::Template {
    pb::Template {
        text: Some(t.text().to_owned()),
        parts: t.parts().iter().map(part_to_pb).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn part_to_pb(p: &Part) -> pb::TemplatePart {
    let part = match p {
        Part::Text(t) => pb::template_part::Part::Text(t.clone()),
        Part::Reference(r) => pb::template_part::Part::from(pb::Reference {
            kind: Some(reference_kind_to_pb(r.kind()).into()),
            text: Some(r.text().to_owned()),
            __buffa_unknown_fields: Default::default(),
        }),
    };
    pb::TemplatePart {
        part: Some(part),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The parts are taken as they came. Nothing here splits the text: what a
/// newer heph splits, this side would perhaps split elsewhere.
pub fn template_from_pb(t: pb::Template) -> anyhow::Result<Template> {
    let pb::Template {
        text,
        parts,
        __buffa_unknown_fields: _,
    } = t;
    let text = required(text, "Template.text")?;
    let parts = each(parts, "Template.parts", part_from_pb)?;
    Template::received(text, parts).context("Template.parts")
}

fn part_from_pb(p: pb::TemplatePart) -> anyhow::Result<Part> {
    use pb::template_part::Part as Pb;
    let pb::TemplatePart {
        part,
        __buffa_unknown_fields: _,
    } = p;
    Ok(match required(part, "TemplatePart.part")? {
        Pb::Text(t) => Part::Text(t),
        Pb::Reference(r) => {
            let pb::Reference {
                kind,
                text,
                __buffa_unknown_fields: _,
            } = *r;
            let kind = required_enum(kind, "Reference.kind")?;
            let kind = reference_kind_from_pb(kind, "Reference.kind")?;
            let text = required(text, "Reference.text")?;
            Part::Reference(Reference::received(kind, text).context("Reference.kind")?)
        }
    })
}

pub fn reference_kind_to_pb(k: ReferenceKind) -> pb::ReferenceKind {
    match k {
        ReferenceKind::Read => pb::ReferenceKind::Read,
        ReferenceKind::RuntimeRead => pb::ReferenceKind::RuntimeRead,
        ReferenceKind::Src => pb::ReferenceKind::Src,
        ReferenceKind::Resource => pb::ReferenceKind::Resource,
        ReferenceKind::Endpoint => pb::ReferenceKind::Endpoint,
    }
}

pub fn reference_kind_from_pb(
    k: pb::ReferenceKind,
    field: &'static str,
) -> anyhow::Result<ReferenceKind> {
    Ok(match k {
        pb::ReferenceKind::Unspecified => bail!(missing(field)),
        pb::ReferenceKind::Read => ReferenceKind::Read,
        pb::ReferenceKind::RuntimeRead => ReferenceKind::RuntimeRead,
        pb::ReferenceKind::Src => ReferenceKind::Src,
        pb::ReferenceKind::Resource => ReferenceKind::Resource,
        pb::ReferenceKind::Endpoint => ReferenceKind::Endpoint,
    })
}

// ---- Types ----

const NO_TYPES: &str = "ParamType.Union.types is empty";
const STRUCT_FIELDS: &str = "ParamType.Struct.fields";

/// Fails only for a union of nothing and for a struct with a name twice.
/// [`ParamType::Any`] is a type without an arm.
pub fn param_type_to_pb(t: &ParamType) -> anyhow::Result<pb::ParamType> {
    use pb::param_type::{Kind, Named, Scalar, Struct, Union, r#struct};
    if let ParamType::Struct(fields) = t {
        once(fields.iter().map(|f| f.name.as_str()), STRUCT_FIELDS)?;
    }
    let kind = match t {
        ParamType::Any => None,
        ParamType::String => Some(Kind::Scalar(Scalar::String.into())),
        ParamType::Bool => Some(Kind::Scalar(Scalar::Bool.into())),
        ParamType::Int => Some(Kind::Scalar(Scalar::Int.into())),
        ParamType::Uint => Some(Kind::Scalar(Scalar::Uint.into())),
        ParamType::Float => Some(Kind::Scalar(Scalar::Float.into())),
        ParamType::Null => Some(Kind::Scalar(Scalar::Null.into())),
        ParamType::List(inner) => Some(Kind::List(Box::new(param_type_to_pb(inner)?))),
        ParamType::Map(inner) => Some(Kind::Map(Box::new(param_type_to_pb(inner)?))),
        ParamType::Union(types) if types.is_empty() => bail!(NO_TYPES),
        ParamType::Union(types) => Some(Kind::from(Union {
            types: each(types, "ParamType.Union.types", param_type_to_pb)?,
            __buffa_unknown_fields: Default::default(),
        })),
        ParamType::Struct(fields) => Some(Kind::from(Struct {
            fields: each(fields, STRUCT_FIELDS, |f| {
                take_apart!(let StructField { name, ty } = f);
                Ok(r#struct::Field {
                    name: Some(name.clone()),
                    ty: param_type_to_pb(ty).with_context(|| name.clone())?.into(),
                    __buffa_unknown_fields: Default::default(),
                })
            })?,
            __buffa_unknown_fields: Default::default(),
        })),
        ParamType::Literal(l) => Some(Kind::Literal(l.clone())),
        variant!(ParamType::Named { name, fallback }) => Some(Kind::from(Named {
            name: Some(name.clone()),
            fallback: param_type_to_pb(fallback)
                .with_context(|| name.clone())?
                .into(),
            __buffa_unknown_fields: Default::default(),
        })),
        #[cfg(not(feature = "in-tree"))]
        _ => bail!("a type of a kind that this plugin does not know"),
    };
    Ok(pb::ParamType {
        kind,
        __buffa_unknown_fields: Default::default(),
    })
}

/// A type without an arm is [`ParamType::Any`]: its sender knew a type that
/// this side does not.
pub fn param_type_from_pb(t: pb::ParamType) -> anyhow::Result<ParamType> {
    use pb::param_type::{Kind, Named, Scalar, Struct, Union, r#struct};
    let pb::ParamType {
        kind,
        __buffa_unknown_fields: _,
    } = t;
    let Some(kind) = kind else {
        return Ok(ParamType::Any);
    };
    Ok(match kind {
        Kind::Scalar(s) => match known(s, "ParamType.scalar")? {
            Scalar::Unspecified => bail!(missing("ParamType.scalar")),
            Scalar::String => ParamType::String,
            Scalar::Bool => ParamType::Bool,
            Scalar::Int => ParamType::Int,
            Scalar::Uint => ParamType::Uint,
            Scalar::Float => ParamType::Float,
            Scalar::Null => ParamType::Null,
        },
        Kind::List(inner) => ParamType::List(Box::new(param_type_from_pb(*inner)?)),
        Kind::Map(inner) => ParamType::Map(Box::new(param_type_from_pb(*inner)?)),
        Kind::Union(u) => {
            let Union {
                types,
                __buffa_unknown_fields: _,
            } = *u;
            if types.is_empty() {
                bail!(NO_TYPES);
            }
            // As sent: the union is the sender's, not normalized here.
            ParamType::Union(each(types, "ParamType.Union.types", param_type_from_pb)?)
        }
        Kind::Struct(s) => {
            let Struct {
                fields,
                __buffa_unknown_fields: _,
            } = *s;
            once(
                fields.iter().filter_map(|f| f.name.as_deref()),
                STRUCT_FIELDS,
            )?;
            ParamType::Struct(each(fields, STRUCT_FIELDS, |f| {
                let r#struct::Field {
                    name,
                    ty,
                    __buffa_unknown_fields: _,
                } = f;
                let name = required(name, "ParamType.Struct.Field.name")?;
                let ty = param_type_from_pb(required_msg(ty, "ParamType.Struct.Field.ty")?)
                    .with_context(|| name.clone())?;
                Ok(made!(StructField::new(name, ty)))
            })?)
        }
        Kind::Literal(l) => ParamType::Literal(l),
        Kind::Named(n) => {
            let Named {
                name,
                fallback,
                __buffa_unknown_fields: _,
            } = *n;
            let name = required(name, "ParamType.Named.name")?;
            let fallback = required_msg(fallback, "ParamType.Named.fallback")?;
            let fallback = param_type_from_pb(fallback).with_context(|| name.clone())?;
            ParamType::named(name, fallback)
        }
    })
}

// ---- Schemas ----

/// `accepts_deferred` does not cross: it reads back as whether any option is
/// `deferred`, which is how `#[derive(Spec)]` sets it. So a schema that says
/// otherwise by hand is not heard. One that says true with no such option,
/// because its references are deeper in a value than the derive looks, has to
/// mark that option: heph refuses its targets' references until then.
pub fn driver_schema_to_pb(s: &DriverSchema) -> anyhow::Result<pb::Schema> {
    take_apart!(let DriverSchema {
        fields,
        accepts_deferred: _,
    } = s);
    schema_to_pb(fields.iter().map(|f| {
        take_apart!(let DriverField {
            name,
            ty,
            doc,
            required,
            deferred,
        } = f);
        schema_field_to_pb(name, ty, doc, *required, *deferred)
    }))
}

pub fn driver_schema_from_pb(s: pb::Schema) -> anyhow::Result<DriverSchema> {
    let fields = schema_from_pb(s, |name, ty, doc, required, deferred| {
        Ok(made!(DriverField::new(name, ty, doc, required) { deferred }))
    })?;
    // heph asks this before `parse`: a driver that takes no reference could
    // read one as plain text, and run with it.
    let accepts_deferred = fields.iter().any(|f| f.deferred);
    Ok(made!(DriverSchema::default() {
        fields,
        accepts_deferred,
    }))
}

pub fn state_schema_to_pb(s: &StateSchema) -> anyhow::Result<pb::Schema> {
    take_apart!(let StateSchema { fields } = s);
    schema_to_pb(fields.iter().map(|f| {
        take_apart!(let StateField {
            name,
            ty,
            doc,
            required,
        } = f);
        schema_field_to_pb(name, ty, doc, *required, false)
    }))
}

/// A field that says it is `deferred` is refused: that is for a driver's
/// options only.
pub fn state_schema_from_pb(s: pb::Schema) -> anyhow::Result<StateSchema> {
    Ok(made!(StateSchema::default() {
        fields: schema_from_pb(s, |name, ty, doc, required, deferred| {
            if deferred {
                bail!("SchemaField.deferred is set on {name:?}, and only a driver's option has it");
            }
            Ok(made!(StateField::new(name, ty, doc, required)))
        })?,
    }))
}

fn schema_to_pb(
    fields: impl Iterator<Item = anyhow::Result<pb::SchemaField>>,
) -> anyhow::Result<pb::Schema> {
    let fields: Vec<_> = fields.collect::<anyhow::Result<_>>()?;
    once(
        fields.iter().filter_map(|f| f.name.as_deref()),
        "Schema.fields",
    )?;
    Ok(pb::Schema {
        fields,
        __buffa_unknown_fields: Default::default(),
    })
}

fn schema_field_to_pb(
    name: &str,
    ty: &ParamType,
    doc: &str,
    required: bool,
    deferred: bool,
) -> anyhow::Result<pb::SchemaField> {
    Ok(pb::SchemaField {
        name: Some(name.to_owned()),
        ty: param_type_to_pb(ty)
            .with_context(|| name.to_owned())?
            .into(),
        doc: unless_empty(doc),
        required: Some(required),
        deferred: deferred.then_some(true),
        __buffa_unknown_fields: Default::default(),
    })
}

fn schema_from_pb<F>(
    s: pb::Schema,
    mut field: impl FnMut(String, ParamType, String, bool, bool) -> anyhow::Result<F>,
) -> anyhow::Result<Vec<F>> {
    let pb::Schema {
        fields,
        __buffa_unknown_fields: _,
    } = s;
    once(
        fields.iter().filter_map(|f| f.name.as_deref()),
        "Schema.fields",
    )?;
    each(fields, "Schema.fields", |f| {
        let pb::SchemaField {
            name,
            ty,
            doc,
            required: is_required,
            deferred,
            __buffa_unknown_fields: _,
        } = f;
        let name = required(name, "SchemaField.name")?;
        let ty = param_type_from_pb(required_msg(ty, "SchemaField.ty")?)
            .with_context(|| name.clone())?;
        field(
            name,
            ty,
            doc.unwrap_or_default(),
            is_required.unwrap_or(false),
            deferred.unwrap_or(false),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::testing::{refused, sent};
    use super::*;
    use buffa::EnumValue;
    use std::collections::HashMap;

    fn template(s: &str) -> Value {
        Value::Template(Box::new(Template::of(s).expect("a template")))
    }

    /// Every arm, the numbers a double and a sign can lose, and nesting.
    fn rich() -> Value {
        let map = HashMap::from([
            ("empty map".to_owned(), Value::Map(HashMap::new())),
            ("empty list".to_owned(), Value::List(vec![])),
            (
                "list".to_owned(),
                Value::List(vec![Value::Float(1.5), Value::Null()]),
            ),
            ("é".to_owned(), Value::String("\0\n${x} é".to_owned())),
            (String::new(), Value::String(String::new())),
        ]);
        Value::List(vec![
            Value::Map(map),
            Value::Bool(true),
            Value::Bool(false),
            Value::Null(),
            Value::Int(i64::MIN),
            Value::Int(3),
            Value::Uint(u64::MAX),
            Value::Uint(3),
            Value::Float(3.0),
            Value::Float(-0.0),
            Value::Float(f64::from_bits(0x7ff8_0000_0000_beef)),
            Value::Float(f64::NEG_INFINITY),
        ])
    }

    fn there_and_back(v: &Value, templates: Templates) -> Value {
        let out = value_to_pb(v, templates).expect("goes out");
        value_from_pb(sent(&out), templates).expect("comes back")
    }

    #[test]
    fn a_value_comes_back_the_same() {
        for templates in [Templates::Allowed, Templates::Refused] {
            let back = there_and_back(&rich(), templates);
            assert!(back.same(&rich()), "{back:?}");
        }
    }

    #[test]
    fn a_template_comes_back_with_its_parts() {
        let every = "$$ ${x} ${read://a:b}${runtime_read://a:b} ${src://a:b}/x \
                     ${resource:cpu} ${endpoint:http}";
        let v = Value::Map(HashMap::from([("k".to_owned(), template(every))]));
        let back = there_and_back(&v, Templates::Allowed);
        assert!(back.same(&v));
        let (Value::Map(back), Value::Map(v)) = (&back, &v) else {
            panic!("a map: {back:?}");
        };
        let (Some(Value::Template(b)), Some(Value::Template(v))) = (back.get("k"), v.get("k"))
        else {
            panic!("a template: {back:?}");
        };
        assert_eq!(b.parts(), v.parts());
        assert_eq!(v.references().count(), ReferenceKind::ALL.len());
    }

    /// Two builds of one map: `HashMap` gives each its own order.
    #[test]
    fn a_map_goes_out_sorted() {
        let build = || Value::Map((0..64).map(|i| (format!("k{i}"), Value::Int(i))).collect());
        let bytes = |v: &Value| {
            buffa::Message::encode_to_vec(&value_to_pb(v, Templates::Refused).expect("goes out"))
        };
        assert_eq!(bytes(&build()), bytes(&build()));
    }

    #[test]
    fn a_template_elsewhere_is_refused_on_both_sides() {
        let v = Value::List(vec![template("${read://a:b}")]);
        let says = "ListValue.items[0]: Value.template is set, and a split reference of heph's \
                    has no place here";
        refused(value_to_pb(&v, Templates::Refused), says);
        let out = value_to_pb(&v, Templates::Allowed).expect("goes out");
        refused(value_from_pb(out, Templates::Refused), says);
    }

    fn yaml(text: &str) -> Yaml {
        serde_yaml::from_str(text).expect(text)
    }

    /// What is written, what goes over the wire, and what the plugin reads.
    fn options() -> Vec<(&'static str, pb::value::Kind, &'static str)> {
        use pb::value::Kind;
        let value = |kind| pb::Value {
            kind: Some(kind),
            ..Default::default()
        };
        let text = |t: &str| Kind::StringVal(t.to_owned());
        let null = || Kind::from(pb::NullValue::default());
        let list = |items: Vec<Kind>| {
            Kind::from(pb::ListValue {
                items: items.into_iter().map(value).collect(),
                ..Default::default()
            })
        };
        let map = |entries: Vec<(&str, Kind)>| {
            let entries = entries.into_iter();
            Kind::from(pb::MapValue {
                entries: entries.map(|(k, v)| (k.to_owned(), value(v))).collect(),
                ..Default::default()
            })
        };
        vec![
            ("~", null(), "~"),
            ("true", Kind::BoolVal(true), "true"),
            ("yes", text("yes"), "yes"),
            ("''", text(""), "''"),
            // Numbers.
            ("3", Kind::IntVal(3), "3"),
            ("0x10", Kind::IntVal(16), "16"),
            (
                "-9223372036854775808",
                Kind::IntVal(i64::MIN),
                "-9223372036854775808",
            ),
            (
                "9223372036854775807",
                Kind::IntVal(i64::MAX),
                "9223372036854775807",
            ),
            (
                "9223372036854775808",
                Kind::UintVal(1 << 63),
                "9223372036854775808",
            ),
            (
                "18446744073709551615",
                Kind::UintVal(u64::MAX),
                "18446744073709551615",
            ),
            ("3.0", Kind::FloatVal(3.0), "3.0"),
            ("-1.5e3", Kind::FloatVal(-1500.0), "-1500.0"),
            (".inf", Kind::FloatVal(f64::INFINITY), ".inf"),
            ("'3'", text("3"), "'3'"),
            // Tags.
            ("!env HOME", text("HOME"), "HOME"),
            (
                "!t {a: !u [!v 1]}",
                map(vec![("a", list(vec![Kind::IntVal(1)]))]),
                "{a: [1]}",
            ),
            // Keys that are no strings.
            ("{1: a}", map(vec![("1\n", text("a"))]), r#"{"1\n": a}"#),
            ("{'1': a}", map(vec![("1", text("a"))]), "{'1': a}"),
            (
                "{true: a, 1.5: b, ~: c}",
                map(vec![
                    ("1.5\n", text("b")),
                    ("null\n", text("c")),
                    ("true\n", text("a")),
                ]),
                r#"{"1.5\n": b, "null\n": c, "true\n": a}"#,
            ),
            (
                "{[x, y]: a}",
                map(vec![("- x\n- y\n", text("a"))]),
                r#"{"- x\n- y\n": a}"#,
            ),
            (
                "{!t k: a}",
                map(vec![("!t k\n", text("a"))]),
                r#"{"!t k\n": a}"#,
            ),
            // Nesting, sorted by its keys.
            (
                "{b: {d: 1, c: [~, {}]}, a: []}",
                map(vec![
                    ("a", list(vec![])),
                    (
                        "b",
                        map(vec![
                            ("c", list(vec![null(), map(vec![])])),
                            ("d", Kind::IntVal(1)),
                        ]),
                    ),
                ]),
                "{a: [], b: {c: [~, {}], d: 1}}",
            ),
        ]
    }

    #[test]
    fn what_an_option_becomes() {
        for (written, kind, read) in options() {
            let out = yaml_to_pb(&yaml(written)).expect(written);
            assert_eq!(out.kind, Some(kind), "{written}");
            let back = yaml_from_pb(sent(&out)).expect(written);
            assert_eq!(back, yaml(read), "{written}");
            // A mapping equals one of another order. Its text does not.
            let text = |y: &Yaml| serde_yaml::to_string(y).expect(written);
            assert_eq!(text(&back), text(&yaml(read)), "{written}");
        }
        let nan = yaml_from_pb(sent(&yaml_to_pb(&yaml(".nan")).expect("goes out")));
        assert!(nan.expect("back").as_f64().is_some_and(f64::is_nan));
    }

    #[test]
    fn what_an_option_is_refused_for() {
        let one = |v: pb::Value| BTreeMap::from([("k".to_owned(), v)]);
        let nested = pb::Value {
            kind: Some(pb::value::Kind::from(pb::MapValue {
                entries: one(pb::Value::default()),
                ..Default::default()
            })),
            ..Default::default()
        };
        refused(
            options_from_pb(one(nested), "CreateConfig.options"),
            "CreateConfig.options[\"k\"]: MapValue.entries[\"k\"]: Value.kind is missing",
        );
        let split = value_to_pb(&template("${read://a:b}"), Templates::Allowed);
        refused(
            options_from_pb(one(split.expect("goes out")), "CreateConfig.options"),
            "CreateConfig.options[\"k\"]: Value.template is set, and a split reference of heph's \
             has no place here",
        );
        // YAML has no way to write it, so there is no text for the key.
        let tagged = |value| {
            Yaml::Tagged(Box::new(serde_yaml::value::TaggedValue {
                tag: serde_yaml::value::Tag::new("t"),
                value,
            }))
        };
        let key = tagged(tagged(yaml("x")));
        let options = Options::from([(
            "k".to_owned(),
            Yaml::Mapping([(key, Yaml::Null)].into_iter().collect()),
        )]);
        let why = options_to_pb(&options, "CreateConfig.options").expect_err("no text");
        let why: Vec<String> = why.chain().take(3).map(ToString::to_string).collect();
        assert_eq!(
            why,
            [
                "CreateConfig.options[\"k\"]",
                "MapValue.entries",
                "writing a key that is no string"
            ]
        );
    }

    /// Each under its own name, whatever is in that.
    #[test]
    fn every_option_keeps_its_name() {
        let named = |of: fn((&str, pb::value::Kind, &str)) -> (String, Yaml)| -> Options {
            options().into_iter().map(of).collect()
        };
        let written = named(|(written, ..)| (written.to_owned(), yaml(written)));
        let read = named(|(written, _, read)| (written.to_owned(), yaml(read)));
        assert_eq!(written.len(), options().len());
        let out = options_to_pb(&written, "CreateConfig.options").expect("goes out");
        let back = options_from_pb(out, "CreateConfig.options").expect("comes back");
        assert_eq!(back, read);
    }

    fn part(part: impl Into<Option<pb::template_part::Part>>) -> pb::TemplatePart {
        pb::TemplatePart {
            part: part.into(),
            ..Default::default()
        }
    }

    fn reference(kind: Option<EnumValue<pb::ReferenceKind>>, text: Option<&str>) -> pb::Template {
        let r = pb::Reference {
            kind,
            text: text.map(str::to_owned),
            ..Default::default()
        };
        pb::Template {
            text: Some("${r}".to_owned()),
            parts: vec![part(pb::template_part::Part::from(r))],
            ..Default::default()
        }
    }

    #[test]
    fn what_a_value_is_refused_for() {
        let read = Some(EnumValue::from(pb::ReferenceKind::Read));
        let nothing = Some(EnumValue::from(pb::ReferenceKind::Unspecified));
        let text = |t: &str| part(pb::template_part::Part::Text(t.to_owned()));
        for (t, says) in [
            (pb::Template::default(), "Template.text is missing"),
            (
                reference(None, Some("${r}")),
                "Template.parts[0]: Reference.kind is missing",
            ),
            (
                reference(nothing, Some("${r}")),
                "Template.parts[0]: Reference.kind is missing",
            ),
            (
                reference(Some(EnumValue::Unknown(77)), Some("${r}")),
                "Template.parts[0]: Reference.kind has the value 77, which is unknown",
            ),
            (
                reference(read, None),
                "Template.parts[0]: Reference.text is missing",
            ),
            (
                reference(read, Some("${src://a:b}")),
                "Template.parts[0]: Reference.kind: \"${src://a:b}\" was sent as a reference of \
                 the kind `read`, and it is one of the kind `src`",
            ),
            (
                reference(read, Some("${s}")),
                "Template.parts: the parts of \"${r}\" do not put together to it: \
                 Reference(Reference { kind: Read, text: \"${s}\" })",
            ),
            (
                pb::Template {
                    parts: vec![part(None)],
                    ..reference(read, None)
                },
                "Template.parts[0]: TemplatePart.part is missing",
            ),
            (
                pb::Template {
                    parts: vec![text("${r}")],
                    ..reference(read, None)
                },
                "Template.parts: \"${r}\" was sent as a template, and none of its parts is a \
                 reference",
            ),
        ] {
            refused(template_from_pb(t), says);
        }
        refused(
            value_from_pb(pb::Value::default(), Templates::Allowed),
            "Value.kind is missing",
        );
        let nested = pb::MapValue {
            entries: [("k".to_owned(), pb::Value::default())].into(),
            ..Default::default()
        };
        let nested = pb::Value {
            kind: Some(pb::value::Kind::from(nested)),
            ..Default::default()
        };
        refused(
            value_from_pb(nested, Templates::Allowed),
            "MapValue.entries[\"k\"]: Value.kind is missing",
        );
    }

    fn field(name: &str, ty: ParamType) -> StructField {
        StructField {
            name: name.to_owned(),
            ty,
        }
    }

    fn rich_type() -> ParamType {
        ParamType::Struct(vec![
            field("string", ParamType::String),
            field("bool", ParamType::Bool),
            field("int", ParamType::Int),
            field("uint", ParamType::Uint),
            field("float", ParamType::Float),
            field("null", ParamType::Null),
            field("list", ParamType::list(ParamType::Any)),
            field("map", ParamType::map(ParamType::String)),
            field("struct", ParamType::Struct(vec![])),
            field(
                "union",
                ParamType::Union(vec![
                    ParamType::Literal(String::new()),
                    ParamType::Literal("a".to_owned()),
                    ParamType::Literal("a".to_owned()),
                ]),
            ),
            field(
                "named",
                ParamType::Named {
                    name: "driver".to_owned(),
                    fallback: Box::new(ParamType::String),
                },
            ),
        ])
    }

    #[test]
    fn a_type_comes_back_the_same() {
        for t in [rich_type(), ParamType::Any] {
            let out = param_type_to_pb(&t).expect("goes out");
            assert_eq!(param_type_from_pb(sent(&out)).expect("comes back"), t);
        }
    }

    #[test]
    fn what_a_type_is_refused_for() {
        use pb::param_type::{Kind, Named, Scalar, Struct, Union, r#struct::Field};
        let ty = |kind: Kind| pb::ParamType {
            kind: Some(kind),
            ..Default::default()
        };
        for (t, says) in [
            (
                ty(Kind::Scalar(Scalar::Unspecified.into())),
                "ParamType.scalar is missing",
            ),
            (
                ty(Kind::Scalar(EnumValue::Unknown(9))),
                "ParamType.scalar has the value 9, which is unknown",
            ),
            (
                ty(Kind::from(Union::default())),
                "ParamType.Union.types is empty",
            ),
            (
                ty(Kind::from(Struct {
                    fields: vec![Field::default()],
                    ..Default::default()
                })),
                "ParamType.Struct.fields[0]: ParamType.Struct.Field.name is missing",
            ),
            (
                ty(Kind::from(Struct {
                    fields: vec![Field {
                        name: Some("x".to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                })),
                "ParamType.Struct.fields[0]: ParamType.Struct.Field.ty is missing",
            ),
            (
                ty(Kind::from(Struct {
                    fields: ["x", "y", "x"]
                        .map(|name| Field {
                            name: Some(name.to_owned()),
                            ty: pb::ParamType::default().into(),
                            ..Default::default()
                        })
                        .into(),
                    ..Default::default()
                })),
                "ParamType.Struct.fields has \"x\" twice",
            ),
            (
                ty(Kind::from(Named::default())),
                "ParamType.Named.name is missing",
            ),
            (
                ty(Kind::from(Named {
                    name: Some("x".to_owned()),
                    ..Default::default()
                })),
                "ParamType.Named.fallback is missing",
            ),
        ] {
            refused(param_type_from_pb(t), says);
        }
        refused(
            param_type_to_pb(&ParamType::list(ParamType::Union(vec![]))),
            "ParamType.Union.types is empty",
        );
        let twice = field("x", ParamType::Any);
        refused(
            param_type_to_pb(&ParamType::Struct(vec![twice.clone(), twice])),
            "ParamType.Struct.fields has \"x\" twice",
        );
    }

    #[test]
    fn a_schema_comes_back_the_same() {
        let driver = DriverSchema {
            fields: vec![
                DriverField {
                    deferred: true,
                    ..DriverField::new("b", rich_type(), "a *doc*", true)
                },
                DriverField::new("a", ParamType::Bool, "", false),
            ],
            accepts_deferred: true,
        };
        let out = driver_schema_to_pb(&driver).expect("goes out");
        let back = driver_schema_from_pb(sent(&out)).expect("comes back");
        assert_eq!(format!("{back:?}"), format!("{driver:?}"));

        let state = StateSchema {
            fields: vec![StateField {
                name: "x".to_owned(),
                ty: rich_type(),
                doc: "why".to_owned(),
                required: true,
            }],
        };
        let out = state_schema_to_pb(&state).expect("goes out");
        let back = state_schema_from_pb(sent(&out)).expect("comes back");
        assert_eq!(format!("{back:?}"), format!("{state:?}"));

        let none = StateSchema { fields: vec![] };
        let out = state_schema_to_pb(&none).expect("goes out");
        assert!(
            state_schema_from_pb(sent(&out))
                .expect("comes back")
                .fields
                .is_empty()
        );
    }

    /// heph refuses a reference for a driver that takes none, so what comes back says whether an option
    /// does: as `#[derive(Spec)]` says it, wherever the option is in the list and whatever its type.
    #[test]
    fn a_driver_takes_references_when_an_option_does() {
        let option = |name: &str, ty: ParamType, deferred| DriverField {
            deferred,
            ..DriverField::new(name, ty, "", false)
        };
        let map = || ParamType::map(ParamType::String);
        let nested = || {
            ParamType::Struct(vec![StructField {
                name: "env".to_owned(),
                ty: map(),
            }])
        };
        for (fields, takes) in [
            (vec![], false),
            (vec![option("a", ParamType::String, false)], false),
            (
                vec![option("a", map(), false), option("b", nested(), false)],
                false,
            ),
            (vec![option("a", ParamType::String, true)], true),
            (vec![option("a", map(), true)], true),
            (vec![option("a", nested(), true)], true),
            (
                vec![
                    option("a", ParamType::String, false),
                    option("b", ParamType::list(ParamType::String), true),
                    option("c", ParamType::String, false),
                ],
                true,
            ),
        ] {
            let schema = DriverSchema {
                fields,
                accepts_deferred: takes,
            };
            let out = driver_schema_to_pb(&schema).expect("goes out");
            let back = driver_schema_from_pb(sent(&out)).expect("comes back");
            assert_eq!(format!("{back:?}"), format!("{schema:?}"));
        }
    }

    #[test]
    fn what_a_schema_is_refused_for() {
        let option = |name: Option<&str>| pb::SchemaField {
            name: name.map(str::to_owned),
            ty: pb::ParamType::default().into(),
            ..Default::default()
        };
        let schema = |fields| pb::Schema {
            fields,
            ..Default::default()
        };
        // What an option leaves out is no and nothing, and no reason to refuse it.
        let got = driver_schema_from_pb(sent(&schema(vec![option(Some("x"))]))).expect("read");
        let least = DriverSchema {
            fields: vec![DriverField::new("x", ParamType::Any, "", false)],
            accepts_deferred: false,
        };
        assert_eq!(format!("{got:?}"), format!("{least:?}"));
        refused(
            driver_schema_from_pb(schema(vec![option(Some("x")), option(Some("x"))])),
            "Schema.fields has \"x\" twice",
        );
        refused(
            driver_schema_from_pb(schema(vec![option(Some("x")), option(None)])),
            "Schema.fields[1]: SchemaField.name is missing",
        );
        refused(
            driver_schema_from_pb(schema(vec![pb::SchemaField {
                ty: Default::default(),
                ..option(Some("x"))
            }])),
            "Schema.fields[0]: SchemaField.ty is missing",
        );
        refused(
            state_schema_from_pb(schema(vec![pb::SchemaField {
                deferred: Some(true),
                ..option(Some("x"))
            }])),
            "Schema.fields[0]: SchemaField.deferred is set on \"x\", and only a driver's option \
             has it",
        );
        let twice = DriverField::new("x", ParamType::Any, "", false);
        refused(
            driver_schema_to_pb(&DriverSchema {
                fields: vec![twice.clone(), twice],
                accepts_deferred: true,
            }),
            "Schema.fields has \"x\" twice",
        );
    }
}
