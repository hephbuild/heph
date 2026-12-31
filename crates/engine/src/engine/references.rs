//! What heph refuses of the references in a target's spec, and the check of
//! `transitive`.
//!
//! The `deferred` module walks a target's own options, and resolves what it
//! finds there. In `transitive` heph resolves nothing. So it refuses a reference
//! there when it takes the spec, for every provider and driver.

use crate::engine::deferred::path_key;
use hcore::htvalue::Value;
use hcore::references::{Read, ReferenceKind, Template, read, unknown};
use hcore::template::has_ref;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::Diagnostic;
use hplugin::driver::TargetAddr;
use hplugin::driver::sandbox::{Env, EnvValue, Sandbox, SandboxParts};
use std::collections::HashMap;

/// A string of a target's spec that heph refuses for the reference in it.
/// `at` says where it is: a path into the options, or into `transitive`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceRefused {
    #[error(
        "`{at}` has `{opening}` where heph cannot read it: the reference is not closed, or is \
         inside another `${{…}}`. Give it a value of its own."
    )]
    Unsplittable { at: String, opening: String },
    #[error("`{at}` has a reference in a key, `{key}`; heph resolves references in values only.")]
    Key { at: String, key: String },
    #[error(
        "`transitive` has a reference in `{at}`, `{reference}`; a consumer has no edge to its \
         target. Put the value in the consumer's own options."
    )]
    Transitive { at: String, reference: String },
    #[error(
        "`transitive` has a param in `{at}`, `{reference}`; heph fills params into the target's \
         own options only. Put the value in the consumer's own options."
    )]
    ParamInTransitive { at: String, reference: String },
    #[error(
        "`{at}` has `{text}`, which is no reference that heph knows, and the target's driver does \
         not take it as text. heph knows {}. If a newer heph has this reference, upgrade heph. If it \
         is meant as text, write it in a shell script as `{}`. No other option, such as `env`, can \
         hold it: build the text inside the script instead.",
        known(),
        joined(text)
    )]
    Unknown { at: String, text: String },
}

/// The forms of the references heph resolves, as a list for a message.
fn known() -> String {
    let forms: Vec<String> = ReferenceKind::ALL
        .into_iter()
        .map(|kind| match kind {
            ReferenceKind::Read | ReferenceKind::RuntimeRead | ReferenceKind::Src => {
                format!("`${{{}://…}}`", kind.word())
            }
            ReferenceKind::Resource | ReferenceKind::Endpoint => {
                format!("`${{{}:…}}`", kind.word())
            }
        })
        .collect();
    forms.join(", ")
}

/// `text`, which begins with `${`, written as two quoted strings that a shell
/// joins. heph finds no `${` in it, and the shell expands nothing.
fn joined(text: &str) -> String {
    let body = text.strip_prefix('$').unwrap_or(text);
    let end = if text.ends_with('}') { "" } else { "…" };
    format!("'$''{body}{end}'")
}

impl ReferenceRefused {
    /// The refusal as an error of `addr`, with the diagnostic every renderer
    /// shows.
    pub(crate) fn of(self, addr: &Addr) -> anyhow::Error {
        let mut d = Diagnostic::new(
            hcore::diagnostic::Stage::Spec,
            format!("{}: {self}", addr.format()),
        )
        .with_addr(addr.format());
        d.restates_source = true;
        anyhow::Error::new(self).context(d)
    }
}

/// The text of the first reference in `t`, to quote.
fn first_text(t: &Template) -> String {
    t.references()
        .next()
        .map(|r| r.text().to_owned())
        .unwrap_or_default()
}

/// Refuse a map key of a target's options that holds a reference. `at` is the
/// path of the map. An unclosed `${` in which no reference begins is the key's
/// own text.
pub(crate) fn check_key(key: &str, at: &str) -> Result<(), ReferenceRefused> {
    let at = || at.to_owned();
    match read(key) {
        Read::Template(_) => Err(ReferenceRefused::Key {
            at: at(),
            key: key.to_owned(),
        }),
        Read::Unsplittable { opening } => Err(ReferenceRefused::Unsplittable {
            at: at(),
            opening: opening.to_owned(),
        }),
        Read::Unclosed(_) | Read::Plain => Ok(()),
    }
}

/// Refuse a `${word://…}` with a word heph does not know, in any key and any
/// value of a target's options. It is for a target whose driver said that such
/// a word is a mistake ([`TargetDef::strict_references`]).
///
/// Runs for every def of such a driver. Allocates nothing when the options hold
/// no such word.
///
/// [`TargetDef::strict_references`]: hplugin::driver::targetdef::TargetDef::strict_references
pub fn check_unknown(options: &HashMap<String, Value>) -> Result<(), ReferenceRefused> {
    let Some((at, text)) = unknown_in(options, "") else {
        return Ok(());
    };
    let text = text.to_owned();
    Err(ReferenceRefused::Unknown { at, text })
}

/// The first unknown word in `map`, by the order of its keys, and where it is:
/// the path of its value, or of the map when it is in a key. `at` is the path of
/// the map, empty for the options.
fn unknown_in<'a>(map: &'a HashMap<String, Value>, at: &str) -> Option<(String, &'a str)> {
    let (key, value) = map
        .iter()
        .filter(|(key, value)| unknown(key).is_some() || holds_unknown(value))
        .min_by_key(|(key, _)| *key)?;
    if let Some(text) = unknown(key) {
        let at = if at.is_empty() { "options" } else { at };
        return Some((at.to_owned(), text));
    }
    let key = path_key(key);
    let at = if at.is_empty() {
        key.into_owned()
    } else {
        format!("{at}.{key}")
    };
    unknown_at(value, at)
}

fn unknown_at(value: &Value, at: String) -> Option<(String, &str)> {
    match value {
        Value::String(s) => Some((at, unknown(s)?)),
        Value::Template(t) => Some((at, unknown(t.text())?)),
        Value::List(items) => {
            let (i, item) = items.iter().enumerate().find(|(_, v)| holds_unknown(v))?;
            unknown_at(item, format!("{at}[{i}]"))
        }
        Value::Map(map) => unknown_in(map, &at),
        _ => None,
    }
}

fn holds_unknown(value: &Value) -> bool {
    match value {
        Value::String(s) => unknown(s).is_some(),
        Value::Template(t) => unknown(t.text()).is_some(),
        Value::List(items) => items.iter().any(holds_unknown),
        Value::Map(map) => map
            .iter()
            .any(|(key, value)| unknown(key).is_some() || holds_unknown(value)),
        _ => false,
    }
}

/// Refuse a reference anywhere in what a target hands its consumers. With
/// `params` (the target declares some), refuse a `${param:<name>}` too. Nothing
/// fills either, so the text would reach every consumer unchanged and be cached.
///
/// Runs for every spec. Allocates nothing for one without a `${` in it.
pub fn check_transitive(sandbox: &Sandbox, params: bool) -> Result<(), ReferenceRefused> {
    let SandboxParts { tools, deps, env } = sandbox.parts();
    // An entry's `id` is not checked: a provider invents it to correlate the
    // entry, and no run reads it.
    for t in tools {
        check_target(&t.r#ref, "tools", &t.group, params)?;
    }
    for d in deps {
        check_target(&d.r#ref, "deps", &d.group, params)?;
    }
    let mut hit: Vec<(&String, &Env)> = env.iter().filter(|(k, v)| env_has_ref(k, v)).collect();
    // The one that is reported must not depend on hash order.
    hit.sort_unstable_by_key(|(k, _)| *k);
    for (name, v) in hit {
        check_str(name, params, || "env".to_owned())?;
        if let EnvValue::Literal(s) = &v.value {
            check_str(s, params, || format!("env.{name}"))?;
        }
        check_str(&v.append_prefix, params, || format!("env.{name}"))?;
    }
    Ok(())
}

fn env_has_ref(name: &str, v: &Env) -> bool {
    has_ref(name)
        || has_ref(&v.append_prefix)
        || matches!(&v.value, EnvValue::Literal(s) if has_ref(s))
}

fn check_target(
    t: &TargetAddr,
    field: &str,
    group: &str,
    params: bool,
) -> Result<(), ReferenceRefused> {
    let at = || match group {
        "" => field.to_owned(),
        g => format!("{field}.{g}"),
    };
    let args = t.r#ref.args.iter().flat_map(|(k, v)| [k.as_str(), v]);
    [group, t.r#ref.package.as_str(), &t.r#ref.name]
        .into_iter()
        .chain(args)
        .chain(t.output.as_deref())
        .chain(t.filters.iter().map(String::as_str))
        .try_for_each(|s| check_str(s, params, at))
}

fn check_str(s: &str, params: bool, at: impl Fn() -> String) -> Result<(), ReferenceRefused> {
    let whole = || format!("transitive.{}", at());
    match read(s) {
        Read::Template(t) => Err(ReferenceRefused::Transitive {
            at: at(),
            reference: first_text(&t),
        }),
        Read::Unsplittable { opening } => Err(ReferenceRefused::Unsplittable {
            at: whole(),
            opening: opening.to_owned(),
        }),
        Read::Unclosed(_) | Read::Plain => match hplugin::param_ref::claimed_in(s) {
            Some(r) if params => Err(ReferenceRefused::ParamInTransitive {
                at: at(),
                reference: r.to_owned(),
            }),
            _ => Ok(()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;
    use hplugin::driver::sandbox::{Dep, Tool};

    fn env(name: &str, value: &str) -> Sandbox {
        let mut sb = Sandbox::default();
        sb.env.insert(
            name.to_owned(),
            Env {
                value: EnvValue::Literal(value.to_owned()),
                hash: true,
                append: false,
                append_prefix: String::new(),
            },
        );
        sb
    }

    fn target(s: &str) -> TargetAddr {
        TargetAddr::parse(s, &PkgBuf::from("p")).expect(s)
    }

    fn refused(sb: &Sandbox) -> String {
        check_transitive(sb, false)
            .expect_err("refused")
            .to_string()
    }

    /// Each outcome of `references::read` in `transitive`.
    #[test]
    fn transitive_is_refused() {
        assert_eq!(
            refused(&env("VER", "v=${read://ver:v}")),
            "`transitive` has a reference in `env.VER`, `${read://ver:v}`; a consumer has no \
             edge to its target. Put the value in the consumer's own options."
        );
        for (s, opening) in [
            ("${A:-${read://a:b}}", "${read://"),
            ("${A:-${resource:cpu}}", "${resource:"),
            ("${read://a:b", "${read://"),
            ("sed 's/${/X/' ${read://a:b}", "${read://"),
        ] {
            let e = refused(&env("V", s));
            assert!(
                e.starts_with(&format!("`transitive.env.V` has `{opening}` where")),
                "{s}: {e}"
            );
        }
        for plain in [
            "",
            "$${read://a:b}",
            "${VAR:-x}",
            "sed 's/${/X/'",
            "${read:",
            "${param:x}",
            "${secret://x}",
            "${A:-${secret://x}}",
            "${secret://x",
        ] {
            check_transitive(&env("V", plain), false).expect(plain);
            check_transitive(&env(plain, "v"), false).expect(plain);
        }
    }

    /// Every string of `transitive`: an env name, a dep's or a tool's address
    /// argument, its filter and its group.
    #[test]
    fn transitive_is_refused_in_every_string() {
        assert!(refused(&env("${read://a:b}", "x")).contains("reference in `env`"));
        let dep = |r: &str, group: &str| {
            let mut sb = Sandbox::default();
            sb.push_dep(Dep {
                r#ref: target(r),
                group: group.to_owned(),
                ..Dep::default()
            });
            sb
        };
        for (sb, at) in [
            (dep("//a:b@x=\"${read://a:b}\"", ""), "`deps`"),
            (dep("//a:b[${read://a:b}]", "g"), "`deps.g`"),
            (dep("//a:b", "${read://a:b}"), "`deps.${read://a:b}`"),
        ] {
            let e = refused(&sb);
            assert!(e.contains(&format!("reference in {at}")), "{e}");
        }
        let mut sb = Sandbox::default();
        sb.push_tool(Tool {
            r#ref: target("//a:b@x=\"${read://a:b}\""),
            ..Tool::default()
        });
        assert!(refused(&sb).contains("reference in `tools`"));
    }

    /// The error says where an unknown word is in the options, and names the
    /// first of several.
    #[test]
    fn unknown_is_found_everywhere() {
        let text = |s: &str| Value::String(s.to_owned());
        let map = |entries: &[(&str, Value)]| -> HashMap<String, Value> {
            let entries = entries.iter().cloned();
            entries.map(|(k, v)| (k.to_owned(), v)).collect()
        };
        let bad = || text("x${raed://a:b}");
        let split = Template::of("${read://a:b}${raed://a:b}").expect("a template");
        for (options, at) in [
            (map(&[("run", bad())]), "run"),
            (
                map(&[("run", Value::List(vec![text("a"), bad()]))]),
                "run[1]",
            ),
            (
                map(&[(
                    "env",
                    Value::Map(map(&[("a.b", bad()), ("A", text("${v//a/b}"))])),
                )]),
                "env.\"a.b\"",
            ),
            (
                map(&[("x", Value::List(vec![Value::Map(map(&[("y", bad())]))]))]),
                "x[0].y",
            ),
            (
                map(&[("env", Value::Map(map(&[("${raed://a:b}", text(""))])))]),
                "env",
            ),
            (map(&[("${raed://a:b}", text(""))]), "options"),
            (map(&[("t", Value::Template(Box::new(split)))]), "t"),
            // The first by name, whatever the order of the map.
            (map(&[("c", bad()), ("a", text("${v}")), ("b", bad())]), "b"),
        ] {
            let refused = check_unknown(&options).expect_err(at);
            assert_eq!(
                refused,
                ReferenceRefused::Unknown {
                    at: at.to_owned(),
                    text: "${raed://a:b}".to_owned()
                }
            );
        }
        let fine = map(&[
            (
                "run",
                Value::List(vec![text("${v//a/b} ${read://a:b} ${v:-http://x}")]),
            ),
            ("n", Value::Int(1)),
        ]);
        check_unknown(&fine).expect("a shell's forms and heph's own");
    }

    #[test]
    fn unknown_says_what_to_write() {
        let refused = |text: &str| {
            let options = HashMap::from([("run".to_owned(), Value::String(text.to_owned()))]);
            check_unknown(&options).expect_err(text).to_string()
        };
        assert_eq!(
            refused("echo ${raed://a:b}"),
            "`run` has `${raed://a:b}`, which is no reference that heph knows, and the target's \
             driver does not take it as text. heph knows `${read://…}`, `${runtime_read://…}`, \
             `${src://…}`, `${resource:…}`, `${endpoint:…}`. If a newer heph has this reference, \
             upgrade heph. If it is meant as text, write it in a shell script as \
             `'$''{raed://a:b}'`. No other option, such as `env`, can hold it: build the text \
             inside the script instead."
        );
        // When the message cannot quote the whole reference, it ends in `…` and
        // the author fills in the rest.
        assert!(refused("${raed://a\n}").contains("`'$''{raed://…'`"));
    }

    #[test]
    fn param_in_transitive_is_refused() {
        let sb = env("V", "a-${param:x}");
        assert_eq!(
            check_transitive(&sb, true)
                .expect_err("refused")
                .to_string(),
            "`transitive` has a param in `env.V`, `${param:x}`; heph fills params into the \
             target's own options only. Put the value in the consumer's own options."
        );
        check_transitive(&sb, false).expect("no params, a shell's form");
        check_transitive(&env("V", "${param:0:3}"), true).expect("a shell's substring");
    }
}
