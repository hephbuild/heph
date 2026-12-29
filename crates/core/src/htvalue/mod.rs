use crate::references::Template;
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub mod signature;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Value {
    String(String),
    Bool(bool),
    Float(f64),
    Int(i64),
    Uint(u64),
    Null(),
    Map(HashMap<String, Value>),
    List(Vec<Value>),
    /// An option string in which heph found a reference, split. heph's walk
    /// puts it in place of the [`Value::String`] before a driver parses its
    /// config, and nothing else makes one.
    ///
    /// Every encoding of it is that of its text: it hashes, prints and
    /// serializes as the string it stands for. It is a shape of its own only
    /// for the option decoder, which refuses it in a field that takes no
    /// reference. It reads back from its encoding as a string.
    #[serde(rename(serialize = "String"), skip_deserializing)]
    Template(#[serde(serialize_with = "template_as_text")] Box<Template>),
}

fn template_as_text<S: serde::Serializer>(t: &Template, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(t.text())
}

/// The most chars [`Value::render`] writes before it cuts the rest to `…`.
pub const RENDER_CAP: usize = 256;

impl Value {
    /// The value in JSON notation — `3`, `["X"]`, `{"X": 1}`, `true`, `null`
    /// — for an error message, never Rust's `Debug` (`Int(3)`). Map keys are
    /// sorted, so the text is stable; a string is escaped as JSON escapes it,
    /// plus every other control character, so it never moves a terminal's
    /// cursor. A float JSON cannot write is `NaN`, `Infinity` or `-Infinity`,
    /// as JavaScript and JSON5 write it. A value whose text would pass
    /// [`RENDER_CAP`] chars is cut there with `…`, so the text is JSON only
    /// when it is short enough.
    pub fn render(&self) -> String {
        let mut out = String::new();
        // `Err` only means the cap was reached, and `…` already says so.
        if write_value(self, &mut out).is_err() {
            debug_assert!(out.ends_with('…'));
        }
        out
    }

    /// Structural equality, order-free for maps, with floats compared by
    /// their bits: `==` calls `-0.0` and `0.0` equal and a `NaN` unequal to
    /// itself, and both would misjudge whether two values are the same.
    pub fn same(&self, other: &Self) -> bool {
        use Value as V;
        match (self, other) {
            (V::Float(x), V::Float(y)) => x.to_bits() == y.to_bits(),
            (V::Map(x), V::Map(y)) => {
                x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| v.same(w)))
            }
            (V::List(x), V::List(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(v, w)| v.same(w))
            }
            (V::String(x), V::String(y)) => x == y,
            (V::Bool(x), V::Bool(y)) => x == y,
            (V::Int(x), V::Int(y)) => x == y,
            (V::Uint(x), V::Uint(y)) => x == y,
            (V::Null(), V::Null()) => true,
            (V::Template(x), V::Template(y)) => x == y,
            // Listed rather than `_`, so a new variant fails to compile until
            // it gets its own arm above.
            (
                V::Template(_)
                | V::Float(_)
                | V::Map(_)
                | V::List(_)
                | V::String(_)
                | V::Bool(_)
                | V::Int(_)
                | V::Uint(_)
                | V::Null(),
                _,
            ) => false,
        }
    }
}

/// The cap was reached: stop writing.
struct Capped;

/// Push `s` onto `out`, or as much of it as fits under the cap and then `…`.
fn push_capped(out: &mut String, s: &str) -> Result<(), Capped> {
    let used = out.chars().count();
    let room = RENDER_CAP.saturating_sub(used);
    if s.chars().count() <= room {
        out.push_str(s);
        return Ok(());
    }
    out.extend(s.chars().take(room));
    out.push('…');
    Err(Capped)
}

fn write_value(v: &Value, out: &mut String) -> Result<(), Capped> {
    match v {
        Value::String(s) => push_capped(out, &quote_str(s)),
        Value::Template(t) => push_capped(out, &quote_str(t.text())),
        Value::Bool(true) => push_capped(out, "true"),
        Value::Bool(false) => push_capped(out, "false"),
        Value::Int(i) => push_capped(out, &i.to_string()),
        Value::Uint(u) => push_capped(out, &u.to_string()),
        Value::Float(f) => push_capped(out, &render_float(*f)),
        Value::Null() => push_capped(out, "null"),
        Value::List(items) => {
            push_capped(out, "[")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    push_capped(out, ", ")?;
                }
                write_value(item, out)?;
            }
            push_capped(out, "]")
        }
        Value::Map(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_unstable();
            push_capped(out, "{")?;
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    push_capped(out, ", ")?;
                }
                push_capped(out, &quote_str(k))?;
                push_capped(out, ": ")?;
                if let Some(item) = m.get(k) {
                    write_value(item, out)?;
                }
            }
            push_capped(out, "}")
        }
    }
}

/// `s` as a JSON string: double-quoted, with `"`, `\` and every control
/// character escaped (`\n`, `\t`, `\u001b`), so it reads as written and never
/// moves a terminal's cursor. JSON requires the escape below U+0020 only;
/// DEL and the C1 controls get it too, in the same `\uXXXX` form.
pub fn quote_str(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c.is_control() => {
                // Writing to a `String` cannot fail.
                write!(out, "\\u{:04x}", u32::from(c)).unwrap_or_default();
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A float in JSON notation, always with a `.` or an exponent so it does not
/// read as an int. JSON has no NaN or infinity; they are written as
/// JavaScript and JSON5 write them, `NaN`, `Infinity` and `-Infinity`, not as
/// `null`, which would say the value was absent.
fn render_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_owned()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else {
        // `Debug` keeps the `.0` that `Display` drops from a whole float.
        format!("{f:?}")
    }
}

/// A [`Value::Template`] is its text here, and in the parsers below: whether
/// a field takes a reference is for the option decoder to say
/// (`hplugin::htspec`), which sees the reference in the text.
pub fn parse_string(v: &Value) -> anyhow::Result<Option<String>> {
    match v {
        Value::Null() => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        Value::Template(t) => Ok(Some(t.text().to_owned())),
        v => Err(anyhow::anyhow!(
            "invalid: expected string, got: {}",
            v.render()
        )),
    }
}

pub fn parse_strings(v: &Value) -> anyhow::Result<Vec<String>> {
    match v {
        Value::Null() => Ok(vec![]),
        Value::List(v) => v
            .iter()
            .try_fold(Vec::new(), |mut acc, v| match parse_string(v)? {
                None => Ok(acc),
                Some(s) => {
                    acc.push(s);

                    Ok(acc)
                }
            }),
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Template(t) => Ok(vec![t.text().to_owned()]),
        v => Err(anyhow::anyhow!(
            "invalid: expected string or [string], got: {}",
            v.render()
        )),
    }
}

/// The error both lenient map parsers return for a value of the wrong shape.
fn map_mismatch(v: &Value) -> anyhow::Error {
    anyhow::anyhow!(
        "invalid: expected string, [string], {{string: string}} or {{string: [string]}} got: {}",
        v.render()
    )
}

pub fn parse_map_string_strings(v: &Value) -> anyhow::Result<HashMap<String, Vec<String>>> {
    match v {
        Value::Map(m) => m
            .iter()
            .map(|(k, v)| parse_strings(v).map(|ss| (k.clone(), ss)))
            .collect(),
        // A list with a bad element reports the whole value, not the element.
        Value::Null() | Value::String(_) | Value::Template(_) | Value::List(_) => {
            match parse_strings(v) {
                Ok(ss) => Ok(HashMap::from([(String::new(), ss)])),
                Err(_) => Err(map_mismatch(v)),
            }
        }
        v => Err(map_mismatch(v)),
    }
}

/// A map whose values are themselves `{string: [string]}` maps — the shape of an
/// attribute that keys a grouped dep map by something else, e.g. an image build's
/// `context_by_platform`. Strict: unlike [`parse_map_string_strings`], there is
/// no bare-string or bare-list shorthand, because the outer key carries meaning
/// (which platform) that cannot be defaulted.
pub fn parse_map_string_map_string_strings(
    v: &Value,
) -> anyhow::Result<HashMap<String, HashMap<String, Vec<String>>>> {
    match v {
        Value::Map(m) => m
            .iter()
            .map(|(k, v)| {
                parse_map_string_strings(v)
                    .with_context(|| format!("key {}", quote_str(k)))
                    .map(|inner| (k.clone(), inner))
            })
            .collect(),
        v => Err(anyhow::anyhow!(
            "invalid: expected {{string: {{string: [string]}}}} got: {}",
            v.render()
        )),
    }
}

pub fn parse_map_string_string(v: &Value) -> anyhow::Result<HashMap<String, String>> {
    match v {
        Value::Null() => Ok(HashMap::new()),
        Value::String(s) => Ok(HashMap::from([(String::new(), s.clone())])),
        Value::Template(t) => Ok(HashMap::from([(String::new(), t.text().to_owned())])),
        Value::Map(m) => m
            .iter()
            .filter_map(|(k, v)| match parse_string(v) {
                Ok(Some(ss)) => Some(Ok((k.clone(), ss))),
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            })
            .collect(),
        v => Err(map_mismatch(v)),
    }
}

pub fn parse_bool(v: &Value) -> anyhow::Result<bool> {
    match v {
        Value::Null() => Ok(false),
        Value::Bool(b) => Ok(*b),
        _ => Err(anyhow::anyhow!(
            "invalid: expected bool, got: {}",
            v.render()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_writes_json_notation() {
        let v = Value::Map(HashMap::from([
            (
                "b".to_owned(),
                Value::List(vec![s("X"), Value::Int(-3), Value::Uint(4)]),
            ),
            ("a".to_owned(), Value::Bool(true)),
            ("c".to_owned(), Value::Null()),
            ("d".to_owned(), Value::Float(1.0)),
            ("e".to_owned(), Value::Bool(false)),
            ("f".to_owned(), Value::Map(HashMap::new())),
            ("g".to_owned(), Value::List(vec![])),
        ]));
        let text = v.render();
        assert_eq!(
            text,
            r#"{"a": true, "b": ["X", -3, 4], "c": null, "d": 1.0, "e": false, "f": {}, "g": []}"#
        );
        // Under the cap the text is JSON, and reads back as the value.
        let back: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(back["a"], serde_json::Value::Bool(true));
        assert_eq!(back["c"], serde_json::Value::Null);
        assert_eq!(back["d"], serde_json::json!(1.0));
    }

    #[test]
    fn render_escapes_strings_as_json() {
        let raw = "q\"\\\x1b\n\t\r\u{8}\u{c}\u{7f}\u{85}é→";
        let text = s(raw).render();
        assert_eq!(text, r#""q\"\\\u001b\n\t\r\b\f\u007f\u0085é→""#, "{text}");
        assert!(!text.chars().any(char::is_control), "{text:?}");
        let back: String = serde_json::from_str(&text).expect("a JSON string");
        assert_eq!(back, raw);
        // A key is quoted as a string is.
        assert_eq!(
            Value::Map(HashMap::from([("a\"b".to_owned(), Value::Int(1))])).render(),
            r#"{"a\"b": 1}"#
        );
    }

    /// Finite floats are JSON numbers; NaN and the infinities, which JSON
    /// cannot write, read as JavaScript writes them rather than as `null`.
    #[test]
    fn render_floats() {
        for (f, want) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (0.1, "0.1"),
            (1e300, "1e300"),
            (1e-7, "1e-7"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            let text = Value::Float(f).render();
            assert_eq!(text, want);
            if f.is_finite() {
                let back: f64 = serde_json::from_str(&text).expect("a JSON number");
                assert_eq!(back.to_bits(), f.to_bits(), "{text}");
            }
        }
    }

    #[test]
    fn render_cuts_at_the_cap() {
        let v = Value::List((0..1000).map(Value::Int).collect());
        let text = v.render();
        assert_eq!(text.chars().count(), RENDER_CAP + 1);
        assert!(text.ends_with('…'));
        // A string longer than the cap is cut inside it, by chars.
        let long = s(&"é".repeat(RENDER_CAP * 2)).render();
        assert_eq!(long.chars().count(), RENDER_CAP + 1);
        assert!(long.starts_with("\"é") && long.ends_with('…'));
    }

    /// F2: no `Int(`/`String(`/`List(` in what a parser says about a value.
    #[test]
    fn parse_errors_name_values_in_json_notation() {
        let errs = [
            parse_string(&Value::Int(3)),
            parse_strings(&Value::Map(HashMap::from([(
                "X".to_owned(),
                Value::Int(1),
            )])))
            .map(|_| None),
            parse_bool(&Value::List(vec![s("X")])).map(|_| None),
            parse_map_string_strings(&Value::Bool(true)).map(|_| None),
        ];
        let texts: Vec<String> = errs
            .into_iter()
            .map(|r| format!("{:#}", r.expect_err("a wrong type fails")))
            .collect();
        for t in &texts {
            for leak in ["Int(", "String(", "List(", "Map(", "Bool("] {
                assert!(!t.contains(leak), "{t}");
            }
        }
        assert!(texts[0].ends_with("got: 3"), "{}", texts[0]);
        assert!(texts[1].ends_with(r#"got: {"X": 1}"#), "{}", texts[1]);
        assert!(texts[2].ends_with(r#"got: ["X"]"#), "{}", texts[2]);
        assert!(texts[3].ends_with("got: true"), "{}", texts[3]);
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    const REF: &str = "a\"b ${read://a:b} $$";

    fn template() -> Value {
        Value::Template(Box::new(Template::of(REF).expect("holds a reference")))
    }

    /// The arm is boxed: every config of every target would grow otherwise.
    #[test]
    fn value_size_is_unchanged() {
        #[expect(dead_code, reason = "only its size is asked for")]
        enum Before {
            String(String),
            Bool(bool),
            Float(f64),
            Int(i64),
            Uint(u64),
            Null(),
            Map(HashMap<String, Value>),
            List(Vec<Value>),
        }
        assert_eq!(size_of::<Value>(), size_of::<Before>());
    }

    /// What encodes a value encodes a template as the string it stands for:
    /// its JSON, which reads back as a string, and what `render` prints.
    #[test]
    fn a_template_encodes_as_its_text() {
        for wrap in [
            |v| v,
            |v| Value::List(vec![v]),
            |v| Value::Map(HashMap::from([("k".to_owned(), v)])),
        ] as [fn(Value) -> Value; 3]
        {
            let (t, text) = (wrap(template()), wrap(s(REF)));
            assert_eq!(t.render(), text.render());
            let json = serde_json::to_string(&t).expect("encode");
            assert_eq!(json, serde_json::to_string(&text).expect("encode"));
            let back: Value = serde_json::from_str(&json).expect("decode");
            assert!(back.same(&text), "{back:?}");
        }
        assert!(template().same(&template()));
        assert!(!template().same(&s(REF)));
    }

    /// Every parser reads a template as it reads its text.
    #[test]
    fn a_template_parses_as_its_text() {
        let (t, text) = (template(), s(REF));
        assert_eq!(parse_string(&t).unwrap(), parse_string(&text).unwrap());
        assert_eq!(parse_strings(&t).unwrap(), parse_strings(&text).unwrap());
        assert_eq!(
            parse_strings(&Value::List(vec![t.clone()])).unwrap(),
            strs(&[REF])
        );
        assert_eq!(
            parse_map_string_strings(&t).unwrap(),
            parse_map_string_strings(&text).unwrap()
        );
        assert_eq!(
            parse_map_string_string(&t).unwrap(),
            parse_map_string_string(&text).unwrap()
        );
        let nested = |v| map(vec![("k", map(vec![("g", v)]))]);
        assert_eq!(
            parse_map_string_map_string_strings(&nested(t.clone())).unwrap(),
            parse_map_string_map_string_strings(&nested(text.clone())).unwrap()
        );
        assert_eq!(err(parse_bool(&t)), err(parse_bool(&text)));
    }

    #[test]
    fn same_compares_floats_by_bits_and_maps_order_free() {
        assert!(!Value::Float(-0.0).same(&Value::Float(0.0)));
        assert!(Value::Float(f64::NAN).same(&Value::Float(f64::NAN)));
        assert!(!Value::Int(1).same(&Value::Uint(1)));
        let a = Value::Map(HashMap::from([
            ("x".to_string(), s("1")),
            ("y".to_string(), s("2")),
        ]));
        let b = Value::Map(HashMap::from([
            ("y".to_string(), s("2")),
            ("x".to_string(), s("1")),
        ]));
        assert!(a.same(&b));
        assert!(!Value::List(vec![s("1"), s("2")]).same(&Value::List(vec![s("2"), s("1")])));
    }

    fn list(vs: Vec<Value>) -> Value {
        Value::List(vs)
    }

    fn map(kvs: Vec<(&str, Value)>) -> Value {
        Value::Map(kvs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn strs(vs: &[&str]) -> Vec<String> {
        vs.iter().map(|v| v.to_string()).collect()
    }

    /// The error text, chain included, of a parse that must fail.
    fn err<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
        format!("{:#}", r.expect_err("expected an error"))
    }

    #[test]
    fn map_string_strings_outputs() {
        let cases: Vec<(Value, HashMap<String, Vec<String>>)> = vec![
            (Value::Null(), HashMap::from([(String::new(), vec![])])),
            (s("a"), HashMap::from([(String::new(), strs(&["a"]))])),
            (
                list(vec![s("a"), Value::Null(), s("b")]),
                HashMap::from([(String::new(), strs(&["a", "b"]))]),
            ),
            (list(vec![]), HashMap::from([(String::new(), vec![])])),
            (map(vec![]), HashMap::new()),
            (
                map(vec![
                    ("x", s("a")),
                    ("y", list(vec![s("b"), s("c")])),
                    ("z", Value::Null()),
                    ("é", s("ü")),
                ]),
                HashMap::from([
                    ("x".to_string(), strs(&["a"])),
                    ("y".to_string(), strs(&["b", "c"])),
                    ("z".to_string(), vec![]),
                    ("é".to_string(), strs(&["ü"])),
                ]),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(parse_map_string_strings(&input).unwrap(), want, "{input:?}");
        }
    }

    #[test]
    fn map_string_strings_errors() {
        let outer =
            "invalid: expected string, [string], {string: string} or {string: [string]} got: ";
        let cases: Vec<(Value, String)> = vec![
            (Value::Bool(true), format!("{outer}true")),
            (Value::Int(1), format!("{outer}1")),
            (Value::Uint(1), format!("{outer}1")),
            (Value::Float(1.5), format!("{outer}1.5")),
            // A list with a bad element reports the whole value, not the element.
            (
                list(vec![s("a"), Value::Int(2)]),
                format!("{outer}[\"a\", 2]"),
            ),
            (
                map(vec![("k", Value::Bool(false))]),
                "invalid: expected string or [string], got: false".to_string(),
            ),
            (
                map(vec![("k", list(vec![Value::Int(3)]))]),
                "invalid: expected string, got: 3".to_string(),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(err(parse_map_string_strings(&input)), want, "{input:?}");
        }
    }

    #[test]
    fn map_string_string_outputs() {
        let cases: Vec<(Value, HashMap<String, String>)> = vec![
            (Value::Null(), HashMap::new()),
            (s("a"), HashMap::from([(String::new(), "a".to_string())])),
            (map(vec![]), HashMap::new()),
            (
                map(vec![("x", s("a")), ("y", Value::Null()), ("é", s("ü"))]),
                HashMap::from([
                    ("x".to_string(), "a".to_string()),
                    ("é".to_string(), "ü".to_string()),
                ]),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(parse_map_string_string(&input).unwrap(), want, "{input:?}");
        }
    }

    #[test]
    fn map_string_string_errors() {
        let outer =
            "invalid: expected string, [string], {string: string} or {string: [string]} got: ";
        let cases: Vec<(Value, String)> = vec![
            (Value::Bool(true), format!("{outer}true")),
            (Value::Int(1), format!("{outer}1")),
            (list(vec![s("a")]), format!("{outer}[\"a\"]")),
            (
                map(vec![("k", list(vec![s("a")]))]),
                "invalid: expected string, got: [\"a\"]".to_string(),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(err(parse_map_string_string(&input)), want, "{input:?}");
        }
    }

    #[test]
    fn map_string_map_string_strings_pins() {
        let input = map(vec![("linux", map(vec![("x", s("a"))])), ("mac", s("b"))]);
        assert_eq!(
            parse_map_string_map_string_strings(&input).unwrap(),
            HashMap::from([
                (
                    "linux".to_string(),
                    HashMap::from([("x".to_string(), strs(&["a"]))])
                ),
                (
                    "mac".to_string(),
                    HashMap::from([(String::new(), strs(&["b"]))])
                ),
            ])
        );
        assert_eq!(
            err(parse_map_string_map_string_strings(&map(vec![(
                "linux",
                Value::Int(1)
            )]))),
            "key \"linux\": invalid: expected string, [string], {string: string} or {string: [string]} got: 1"
        );
        assert_eq!(
            err(parse_map_string_map_string_strings(&s("a"))),
            "invalid: expected {string: {string: [string]}} got: \"a\""
        );
    }
}
