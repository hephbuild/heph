//! A JSON tree that keeps every member of an object, in document order,
//! duplicates included.
//!
//! `serde_json::Value` and serde's derived map impls keep the last of two
//! members with one key, so a manifest listing `"lib"` twice in `assets` would
//! silently lose the first. The manifest parser reads the document into this
//! tree instead and refuses a repeated key itself, with a message naming where
//! it is.

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// One JSON value. An object is its members in document order.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// How a message names this value's type: the value itself for a number
    /// or a string, the type otherwise (`entries.functions is the number 1`).
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Null => "null".to_owned(),
            Self::Bool(_) => "a boolean".to_owned(),
            Self::Number(n) => format!("the number {n}"),
            Self::String(s) => format!("the string \"{}\"", s.escape_default()),
            Self::Array(_) => "an array".to_owned(),
            Self::Object(_) => "an object".to_owned(),
        }
    }

    /// The first key given twice anywhere in this value, with the JSON path
    /// of the object holding it (relative to this value, `""` for itself).
    pub(super) fn first_duplicate(&self) -> Option<(String, &str)> {
        match self {
            Self::Object(members) => {
                if let Some(key) = duplicate_key(members) {
                    return Some((String::new(), key));
                }
                members.iter().find_map(|(k, v)| {
                    v.first_duplicate()
                        .map(|(path, dup)| (format!(".{}{path}", super::key_label(k)), dup))
                })
            }
            Self::Array(items) => items.iter().enumerate().find_map(|(i, v)| {
                v.first_duplicate()
                    .map(|(path, dup)| (format!("[{i}]{path}"), dup))
            }),
            _ => None,
        }
    }

    /// This value as a `serde_json::Value`. Callers refuse duplicate keys
    /// first ([`first_duplicate`](Self::first_duplicate)); a repeated key here
    /// would keep its last value.
    pub(super) fn into_value(self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(b) => serde_json::Value::Bool(b),
            Self::Number(n) => serde_json::Value::Number(n),
            Self::String(s) => serde_json::Value::String(s),
            Self::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(Self::into_value).collect())
            }
            Self::Object(members) => serde_json::Value::Object(
                members
                    .into_iter()
                    .map(|(k, v)| (k, v.into_value()))
                    .collect(),
            ),
        }
    }
}

/// The first key that appears twice among `members`, in document order of
/// its second appearance.
pub(super) fn duplicate_key(members: &[(String, Json)]) -> Option<&str> {
    let mut seen = std::collections::HashSet::with_capacity(members.len());
    members
        .iter()
        .map(|(k, _)| k.as_str())
        .find(|k| !seen.insert(*k))
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsonVisitor)
    }
}

/// The key serde_json's `arbitrary_precision` feature wraps a number in.
const ARBITRARY_PRECISION_KEY: &str = "$serde_json::private::Number";

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Json, D::Error> {
        Json::deserialize(deserializer)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Json, E> {
        Ok(Json::Bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Json, E> {
        Ok(Json::Number(v.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Json, E> {
        serde_json::Number::from_f64(v)
            .map(Json::Number)
            .ok_or_else(|| E::custom("a number that is not finite"))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Json, E> {
        Ok(Json::String(v.to_owned()))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Json, E> {
        Ok(Json::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(item) = seq.next_element::<Json>()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut members = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some((key, value)) = map.next_entry::<String, Json>()? {
            members.push((key, value));
        }
        // With serde_json's `arbitrary_precision` feature (on whenever any
        // crate in the build enables it), a number arrives as this one-member
        // map holding its text.
        if let [(key, Json::String(text))] = members.as_slice()
            && key == ARBITRARY_PRECISION_KEY
        {
            return text
                .parse::<serde_json::Number>()
                .map(Json::Number)
                .map_err(serde::de::Error::custom);
        }
        Ok(Json::Object(members))
    }
}

/// Parses `bytes` as one JSON document into a [`Json`] tree.
pub(super) fn parse(bytes: &[u8]) -> Result<Json, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let value = Json::deserialize(&mut de)?;
    de.end()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_duplicates_and_order() {
        let j = parse(br#"{"b": 1, "a": 2, "b": 3}"#).unwrap();
        let Json::Object(members) = &j else {
            panic!("not an object: {j:?}");
        };
        let keys: Vec<&str> = members.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["b", "a", "b"]);
        assert_eq!(j.first_duplicate(), Some((String::new(), "b")));
    }

    #[test]
    fn nested_duplicate_path() {
        let j = parse(br#"{"x": [{"y": {"k": 1, "k": 2}}]}"#).unwrap();
        assert_eq!(j.first_duplicate(), Some((".x[0].y".to_owned(), "k")));
    }

    #[test]
    fn int_and_float_differ() {
        let a = parse(b"1").unwrap().into_value();
        let b = parse(b"1.0").unwrap().into_value();
        assert_ne!(a, b);
    }

    #[test]
    fn trailing_garbage_refused() {
        assert!(parse(b"{} x").is_err());
    }
}
