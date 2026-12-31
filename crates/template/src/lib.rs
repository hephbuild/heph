//! The template renderer, shared by the `template` driver and the `tmpl` applet.
//!
//! Do not copy it, although it is small. The two safety properties below are
//! *configuration*, and two copies of a configuration drift apart. A loader
//! enabled in only one copy would be a hole in the sandbox that nobody notices.
//!
//! * **A template cannot read an undeclared file.** The environment is built
//!   with no loader, so `{% include %}` and `{% import %}` have nothing to
//!   resolve against. They fail and never read the filesystem.
//! * **The error for an undefined variable names the variable.** Undefined
//!   behaviour is strict, and the referenced variables are checked against the
//!   supplied ones *before* rendering. minijinja's own message is
//!   `undefined value (in template:1)`, which does not say what is missing.

use anyhow::Context as _;
use std::collections::BTreeMap;

/// Bump this when rendering changes: a minijinja upgrade that alters output, or
/// a change to the environment configured here.
///
/// Consumers fold this into their cache key, because the rendered bytes depend
/// on the renderer as well as on the template. If the renderer changed and the
/// key did not, the cache would serve the old rendering forever. Two hashes
/// hold it:
/// * the def hash of the `template` driver;
/// * the def hash of every exec target while the builtin toolbox is on
///   (`crates/plugin-exec`), because the `tmpl` applet renders through here and
///   is on the `PATH` of every exec target.
///
/// `derived_values_render_as_pinned` below fails when the renderer's output
/// changes, as a reminder to bump this.
pub const TEMPLATE_FORMAT_VERSION: u32 = 3;

/// Render `template` with `vars`.
///
/// `vars` is a `BTreeMap` rather than a `HashMap` on purpose: callers hash it
/// into a cache key, and a `HashMap`'s iteration order is randomized per
/// process.
pub fn render(template: &str, vars: &BTreeMap<String, String>) -> anyhow::Result<String> {
    let mut env = minijinja::Environment::new();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    // minijinja drops a template's final newline by default. These templates
    // render *files*, and a POSIX text file ends with a newline. Without it,
    // every diff against the file shows a change on the last line.
    let syntax = minijinja::syntax::SyntaxConfig::builder()
        .keep_trailing_newline(true)
        .build()
        .context("configure template syntax")?;
    env.set_syntax(syntax);
    env.add_template("template", template)
        .context("compile template")?;
    let tmpl = env.get_template("template").context("load template")?;

    let missing = missing_variables(&tmpl, vars);
    if !missing.is_empty() {
        let supplied: Vec<&str> = vars.keys().map(String::as_str).collect();
        anyhow::bail!(
            "template uses {} that `vars` does not supply: {}. Supplied: {}",
            if missing.len() == 1 {
                "a variable"
            } else {
                "variables"
            },
            missing.join(", "),
            if supplied.is_empty() {
                "nothing".to_string()
            } else {
                supplied.join(", ")
            },
        );
    }

    // Every var is a string, so the context is a plain map of them; no serde.
    let ctx = minijinja::Value::from_pairs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    tmpl.render(ctx).context("render template")
}

/// The variables `tmpl` references that `vars` does not supply.
///
/// Compared on the *root* of a dotted path: minijinja reports
/// `{{ cfg.port }}` as the undeclared name `cfg.port`, so comparing the whole
/// path would reject every template that reads a field or calls a method.
/// Loop-bound names are not reported by minijinja at all.
fn missing_variables(
    tmpl: &minijinja::Template<'_, '_>,
    vars: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut m: Vec<String> = tmpl
        .undeclared_variables(true)
        .into_iter()
        .map(|name| name.split('.').next().unwrap_or(&name).to_string())
        .filter(|root| !vars.contains_key(root))
        .collect();
    m.sort_unstable();
    m.dedup();
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn the_trailing_newline_survives() {
        // Templates render files, and a text file without its final newline is
        // wrong.
        assert_eq!(render("a\n", &vars(&[])).expect("render"), "a\n");
    }

    /// Pins what the renderer prints for values that a template derives itself.
    /// Every var is a string, but an expression can produce a bool, `none`, a
    /// sequence or a number, and minijinja releases differ in how they print
    /// each of those. If one of these changes, bump `TEMPLATE_FORMAT_VERSION`
    /// in the same change.
    #[test]
    fn derived_values_render_as_pinned() {
        let v = vars(&[("x", "a"), ("csv", "a,b")]);
        let r = |t: &str| render(t, &v).expect("render");
        assert_eq!(
            r("{{ x == 'a' }} {{ x == 'b' }} {{ none }}"),
            "True False None"
        );
        assert_eq!(r("{{ csv | split(',') }}"), "['a', 'b']");
        assert_eq!(
            r("{{ 7 // 2 }} {{ 7 % 2 }} {{ 2.5 | round }} {{ -2 ** 2 }}"),
            "3 1 2.0 4"
        );
        // minijinja compares without case since 3.0.1. A byte comparison would
        // give `B`.
        assert_eq!(r("{{ ['B', 'a'] | min }}"), "a");
    }

    #[test]
    fn renders_declared_variables() {
        assert_eq!(
            render(
                "hello {{ name }} x{{ n }}",
                &vars(&[("name", "world"), ("n", "3")])
            )
            .expect("render"),
            "hello world x3"
        );
    }

    #[test]
    fn an_undefined_variable_is_an_error_that_names_itself() {
        let err = render("port = {{ prot }}", &vars(&[("port", "80")])).expect_err("must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("prot"),
            "the error must name the variable: {msg}"
        );
        assert!(msg.contains("port"), "and say what was supplied: {msg}");
    }

    #[test]
    fn a_template_cannot_reach_the_filesystem() {
        // No loader is configured, so `include` has nothing to resolve against.
        let err = render("{% include '/etc/passwd' %}", &vars(&[])).expect_err("must fail");
        assert!(
            !format!("{err:#}").contains("root:"),
            "a template must never read a host file"
        );
    }

    #[test]
    fn attribute_access_checks_the_root_variable() {
        let err = render("{{ cfg.port }}", &vars(&[("cfg", "x")])).expect_err("strict mode");
        assert!(
            !format!("{err:#}").contains("does not supply"),
            "the root is supplied, so this is not a missing variable"
        );
    }

    #[test]
    fn a_loop_variable_is_not_reported_as_missing() {
        assert_eq!(
            render(
                "{% for item in items %}[{{ item }}]{% endfor %}",
                &vars(&[("items", "ab")])
            )
            .expect("render"),
            "[a][b]"
        );
    }
}
