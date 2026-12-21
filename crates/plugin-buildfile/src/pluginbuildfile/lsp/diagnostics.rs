//! Static validation of `target(...)` and `provider_state(...)` keyword arguments
//! against the engine's driver / provider-state schemas, surfaced as LSP
//! diagnostics (the editor's red squiggle) on the offending key or value.
//!
//! This runs from [`super::context::HephLspContext::parse_file_with_contents`]
//! whenever the buffer parses — it walks the AST, so it needs precise source
//! spans, but it does not need the buffer to *evaluate* (it works mid-edit, the
//! moment a bad key is typed, exactly like the textual completion does).
//!
//! Three checks per recognized call:
//! - **Wrong type** — a keyword argument whose value is a literal that doesn't
//!   match the field's declared [`ParamType`]. Non-literal values (variables,
//!   concatenations, calls) carry no statically-known type, so they're left alone.
//! - **Unknown key** — a keyword argument that names no known field. Only emitted
//!   when the *complete* set of valid keys is known: the driver / provider is
//!   resolved from a string-literal `driver=` / `provider=` argument and its schema
//!   is available. Otherwise the key might legitimately belong to an unresolved
//!   schema, so we stay silent rather than risk a false positive.
//! - **Missing required key** — a required field (a base field, or a driver/
//!   provider-schema field once resolved) with no keyword argument supplying
//!   it. Anchored on the call's callee token, since there's no key token to
//!   underline. Suppressed entirely when the call includes a `*args`/`**kwargs`
//!   splat — it could supply any key at runtime, so a "missing" field isn't
//!   necessarily missing.
//!
//! All three apply only to heph's *builtins*. A buffer that binds `target` or
//! `provider_state` itself — a `def`, an assignment, a `load(...)` import — is
//! calling its own function, whose signature is nothing the engine knows: a
//! `def target(name, **kwargs)` macro legitimately takes any key. Checking such
//! a call against the builtin's schema would underline valid code, so a
//! shadowed name is skipped entirely.
//!
//! With the buildfile option `requireTypeAnnotations` on, each `def`
//! parameter without a type is marked too, from the same checker
//! `build-lint-check` runs (`checks::annotations`). Type errors are not shown
//! here (E3 in the BUILD-file checks spec).

use super::site::{self, Doc};
use crate::pluginbuildfile::ast::walk_expr;
use crate::pluginbuildfile::checks::annotations;
use crate::pluginbuildfile::checks::targets::ChecksOptions;
use crate::pluginbuildfile::run_file::target_base_fields;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::lsp::LspEngine;
use lsp_types::{Diagnostic, DiagnosticSeverity, Range};
use starlark::codemap::Span;
use starlark::syntax::AstModule;
use starlark::syntax::ast::{Argument, AstArgument, AstExpr, AstLiteral, Expr};
use std::collections::{HashMap, HashSet};

/// Which recognized builtin a call site is.
enum Callee {
    Target,
    ProviderState,
}

/// Validate every `target(...)` / `provider_state(...)` call in `ast`, returning a
/// diagnostic per invalid keyword argument (unknown key or type mismatch).
///
/// Shadowing and the selected driver/provider come from the site resolver's
/// helpers over the same document (`doc`), so diagnostics, hover and
/// completion never disagree about either.
pub(crate) fn validate(ast: &AstModule, doc: &Doc<'_>, engine: &dyn LspEngine) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    // `Stmt::visit_expr` yields each top-level expression across all nested
    // statements; `walk_expr` then descends into sub-expressions, so nested calls
    // (e.g. inside a list or another call) are covered too.
    ast.statement().visit_expr(|top| {
        walk_expr(top, &mut |e| {
            if let Expr::Call(callee_expr, args) = &e.node
                && let Expr::Identifier(id) = &callee_expr.node
            {
                let name = id.node.ident.as_str();
                // The buffer's own `target`/`provider_state`, not heph's — its
                // signature is unknown here, so there is nothing to check against.
                if site::is_rebound(doc.overlay, name) {
                    return;
                }
                let callee = match name {
                    "target" => Callee::Target,
                    "provider_state" => Callee::ProviderState,
                    _ => return,
                };
                let selected = site::selected_after(doc, callee_expr.span.end().get() as usize);
                check_call(
                    ast,
                    engine,
                    callee_expr.span,
                    &args.args,
                    callee,
                    selected,
                    &mut out,
                );
            }
        });
    });
    // `requireTypeAnnotations`: each unannotated `def` parameter, marked at
    // the parameter, from the checker `build-lint-check` runs. It reads the
    // parse only, so a document that does not evaluate is marked too. Type
    // errors stay out of the editor (E3).
    if requires_annotations(engine) {
        out.extend(
            annotations::missing(ast)
                .into_iter()
                .map(|m| diag(ast, m.span, m.message)),
        );
    }
    out
}

/// Whether the workspace's buildfile options turn `requireTypeAnnotations`
/// on. An option that does not decode reads as off here: the engine refuses
/// it at startup, which is where that error belongs.
fn requires_annotations(engine: &dyn LspEngine) -> bool {
    ChecksOptions::from_options(&engine.provider_options("buildfile"))
        .is_ok_and(|o| o.require_type_annotations)
}

/// `selected` is the call's string-literal `driver = "…"` (or `provider =
/// "…"`), as the site resolver reads it.
fn check_call(
    ast: &AstModule,
    engine: &dyn LspEngine,
    callee_span: Span,
    args: &[AstArgument],
    callee: Callee,
    selected: Option<String>,
    out: &mut Vec<Diagnostic>,
) {
    // The known fields (name, type, required). Base fields (`target`'s
    // `name`/`driver`/…, or `provider_state`'s `provider`) are always pushed
    // first; `base_count` marks where they end and driver/provider-schema
    // fields begin, so a missing-required message can attribute a field to
    // the right source without formatting/cloning a label for every field up
    // front — only the (at most one) field that's actually missing needs it.
    let mut known: Vec<(String, ParamType, bool)> = Vec::new();
    let base_label: &str;
    let base_count: usize;
    let mut schema_label: Option<String> = None;
    let complete;
    let ctx;
    match callee {
        Callee::Target => {
            base_label = "`target`";
            known.extend(
                target_base_fields()
                    .into_iter()
                    .map(|f| (f.name, f.ty, f.required)),
            );
            base_count = known.len();
            // Driver-specific config fields are only known once the driver is
            // resolved from a string-literal `driver=`. Without it (or with an
            // unknown driver) any extra key might be a valid driver field, and
            // we can't tell whether the driver's required fields are missing.
            match selected
                .clone()
                .and_then(|d| engine.driver_schema(&d).map(|s| (d, s)))
            {
                Some((driver, schema)) => {
                    known.extend(
                        schema
                            .fields
                            .into_iter()
                            .map(|f| (f.name, f.ty, f.required)),
                    );
                    complete = true;
                    ctx = format!("`target` or the `{driver}` driver");
                    schema_label = Some(format!("the `{driver}` driver"));
                }
                None => {
                    complete = false;
                    ctx = String::new();
                }
            }
        }
        Callee::ProviderState => {
            base_label = "`provider_state`";
            // `provider` is always a valid (string) key, and required.
            known.push(("provider".to_string(), ParamType::String, true));
            base_count = known.len();
            match selected
                .clone()
                .and_then(|p| engine.provider_state_schema(&p).map(|s| (p, s)))
            {
                Some((provider, schema)) => {
                    known.extend(
                        schema
                            .fields
                            .into_iter()
                            .map(|f| (f.name, f.ty, f.required)),
                    );
                    complete = true;
                    ctx = format!("the `{provider}` provider");
                    schema_label = Some(format!("the `{provider}` provider"));
                }
                None => {
                    complete = false;
                    ctx = String::new();
                }
            }
        }
    }

    let mut provided: HashSet<&str> = HashSet::new();
    // A `*args`/`**kwargs` splat could supply any key at runtime, so a missing
    // key isn't necessarily missing — stay silent rather than risk a false
    // positive.
    let mut has_splat = false;

    for arg in args {
        match &arg.node {
            Argument::Named(name, value) => {
                let key = name.node.as_str();
                provided.insert(key);
                match known.iter().find(|(n, _, _)| n == key) {
                    // A known field: flag a literal value whose type doesn't match.
                    Some((_, ty, _)) => {
                        if let Some(v) = literal_value(value)
                            && !value_matches(ty, &v)
                        {
                            out.push(diag(
                                ast,
                                value.span,
                                format!(
                                    "`{key}` expects {}, got {}",
                                    ty.render(),
                                    ty.describe_mismatch(&v)
                                ),
                            ));
                        }
                    }
                    // An unknown key — only an error when the valid set is exhaustive.
                    None if complete => {
                        out.push(diag(
                            ast,
                            name.span,
                            format!("unknown field `{key}` for {ctx}"),
                        ));
                    }
                    None => {}
                }
            }
            Argument::Args(_) | Argument::KwArgs(_) => has_splat = true,
            Argument::Positional(_) => {}
        }
    }

    if !has_splat {
        // A schema field can share a name with a base field (unusual, but not
        // forbidden); on collision the base field wins, mirroring the
        // first-match `.find()` lookup used for type-checking above.
        let mut seen: HashSet<&str> = HashSet::new();
        for (i, (name, _, required)) in known.iter().enumerate() {
            if !seen.insert(name.as_str()) {
                continue;
            }
            if *required && !provided.contains(name.as_str()) {
                let label = if i < base_count {
                    base_label
                } else {
                    schema_label.as_deref().expect(
                        "schema fields are only appended to `known` once resolved, alongside `schema_label`",
                    )
                };
                out.push(diag(
                    ast,
                    callee_span,
                    format!("missing required field `{name}` for {label}"),
                ));
            }
        }
    }
}

/// The [`Value`] of a literal expression, or `None` when the expression isn't a
/// statically-evaluable literal (a variable, call, concatenation, f-string, …).
/// Numeric values are placeholders — only the *kind* matters for type-checking,
/// except a leading minus, which is tracked so a uint field rejects it. A
/// string keeps its text, which a field of literals is checked against.
/// Mirrors `run_file::starlark_to_rust` so the kinds line up with what the engine
/// would produce at eval time.
fn literal_value(expr: &AstExpr) -> Option<Value> {
    match &expr.node {
        Expr::Literal(AstLiteral::String(s)) => Some(Value::String(s.node.clone())),
        Expr::Literal(AstLiteral::Int(_)) => Some(Value::Int(0)),
        Expr::Literal(AstLiteral::Float(_)) => Some(Value::Float(0.0)),
        // A negated literal: a non-negative int/float becomes negative.
        Expr::Minus(inner) => match &inner.node {
            Expr::Literal(AstLiteral::Int(_)) => Some(Value::Int(-1)),
            Expr::Literal(AstLiteral::Float(_)) => Some(Value::Float(-1.0)),
            _ => None,
        },
        // `True` / `False` / `None` are identifiers in Starlark, not literals.
        Expr::Identifier(id) => match id.node.ident.as_str() {
            "True" => Some(Value::Bool(true)),
            "False" => Some(Value::Bool(false)),
            "None" => Some(Value::Null()),
            _ => None,
        },
        // A list is a literal only if every element is — otherwise its element
        // type can't be checked, so treat the whole thing as non-literal.
        Expr::List(items) => items
            .iter()
            .map(literal_value)
            .collect::<Option<Vec<_>>>()
            .map(Value::List),
        // A dict literal: string-literal keys (heph maps are string-keyed) with
        // literal values.
        Expr::Dict(pairs) => {
            let mut m = HashMap::with_capacity(pairs.len());
            for (k, v) in pairs {
                let key = match &k.node {
                    Expr::Literal(AstLiteral::String(s)) => s.node.clone(),
                    _ => return None,
                };
                m.insert(key, literal_value(v)?);
            }
            Some(Value::Map(m))
        }
        _ => None,
    }
}

/// Whether `v` satisfies `ty`. Like [`ParamType::matches`] but lenient on numeric
/// literals: an int literal satisfies a `uint` (when non-negative) or `float`
/// field, since Starlark has a single integer literal kind.
fn value_matches(ty: &ParamType, v: &Value) -> bool {
    match (ty, v) {
        (ParamType::Union(types), _) => ParamType::judges(types, v).any(|t| value_matches(t, v)),
        (ParamType::Named { fallback, .. }, _) => value_matches(fallback, v),
        (ParamType::Uint, Value::Int(i)) => *i >= 0,
        (ParamType::Float, Value::Int(_)) => true,
        (ParamType::List(inner), Value::List(items)) => {
            items.iter().all(|e| value_matches(inner, e))
        }
        (ParamType::Map(value), Value::Map(m)) => m.values().all(|e| value_matches(value, e)),
        (ParamType::Struct(fields), Value::Map(m)) => m.iter().all(|(k, v)| {
            fields
                .iter()
                .find(|f| &f.name == k)
                .is_some_and(|f| value_matches(&f.ty, v))
        }),
        _ => ty.matches(v),
    }
}

/// An error diagnostic over `span` with heph as the source (so the editor groups
/// it apart from the stock Starlark diagnostics).
fn diag(ast: &AstModule, span: Span, message: String) -> Diagnostic {
    let range: Range = ast.file_span(span).resolve_span().into();
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("heph".to_string()),
        message,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::htvalue::signature::ParamType;
    use hplugin::driver::{DriverField, DriverSchema};
    use hplugin::provider::{StateField, StateSchema};
    use starlark::syntax::AstModule;
    use std::path::Path;

    /// An engine exposing one driver (`exec` with a required string `cmd` and an
    /// optional bool `verbose`) and one provider state schema (`go` with a bool
    /// `go_codegen_root`).
    struct FakeEngine;

    impl hplugin::lsp::LspEngine for FakeEngine {
        fn root(&self) -> &Path {
            Path::new("/ws")
        }
        fn function_registry(&self) -> std::sync::Arc<hplugin::function::FunctionRegistry> {
            std::sync::Arc::new(hplugin::function::FunctionRegistry::default())
        }
        fn driver_schema(&self, name: &str) -> Option<DriverSchema> {
            match name {
                "exec" => Some(DriverSchema {
                    accepts_deferred: false,
                    fields: vec![
                        DriverField {
                            name: "cmd".to_string(),
                            ty: ParamType::String,
                            doc: String::new(),
                            required: true,
                            deferred: false,
                        },
                        DriverField {
                            name: "verbose".to_string(),
                            ty: ParamType::Bool,
                            doc: String::new(),
                            required: false,
                            deferred: false,
                        },
                        DriverField {
                            name: "workdir".to_string(),
                            ty: ParamType::one_of(["caller", "tree_root"]),
                            doc: String::new(),
                            required: false,
                            deferred: false,
                        },
                        // A closed set nested in a dict of structs, like go's
                        // `variants`.
                        DriverField {
                            name: "variants".to_string(),
                            ty: ParamType::map(ParamType::strukt(vec![(
                                "buildmode",
                                ParamType::one_of(["exe", "pie"]),
                            )])),
                            doc: String::new(),
                            required: false,
                            deferred: false,
                        },
                        // A union of structs told apart by `kind`, beside a
                        // member taking any dict, like a presentation's
                        // `helper`.
                        DriverField {
                            name: "tagged".to_string(),
                            ty: ParamType::union(vec![
                                ParamType::strukt(vec![
                                    ("kind", ParamType::literal("a")),
                                    ("hosts", ParamType::list(ParamType::String)),
                                ]),
                                ParamType::map(ParamType::String),
                            ]),
                            doc: String::new(),
                            required: false,
                            deferred: false,
                        },
                    ],
                }),
                // A required field that collides with a base `target` field
                // name — exercises the dedup/first-wins path in the
                // missing-required check.
                "shadow" => Some(DriverSchema {
                    accepts_deferred: false,
                    fields: vec![DriverField {
                        name: "name".to_string(),
                        ty: ParamType::Int,
                        doc: String::new(),
                        required: true,
                        deferred: false,
                    }],
                }),
                _ => None,
            }
        }
        fn driver_names(&self) -> Vec<String> {
            vec!["exec".to_string(), "shadow".to_string()]
        }
        fn provider_names(&self) -> Vec<String> {
            vec!["go".to_string()]
        }
        fn provider_state_schema(&self, name: &str) -> Option<StateSchema> {
            (name == "go").then(|| StateSchema {
                fields: vec![StateField {
                    name: "go_codegen_root".to_string(),
                    ty: ParamType::Bool,
                    doc: String::new(),
                    required: false,
                }],
            })
        }
        fn provider_options(&self, _name: &str) -> hplugin::config::Options {
            Default::default()
        }
        fn list_packages(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn list_targets(&self, _package: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Validate `content` the way the server does: its tokens and overlay
    /// beside its AST.
    fn validate_src(content: &str) -> Vec<lsp_types::Diagnostic> {
        let ast = AstModule::parse("BUILD", content.to_string(), &hxstarlark_fmt::DIALECT).unwrap();
        let tokens = super::super::lex::lex(content);
        let overlay = site::overlay_of(&ast);
        let doc = Doc {
            text: content,
            tokens: &tokens,
            overlay: Some(&overlay),
            ast: site::AstState::Current,
        };
        validate(&ast, &doc, &FakeEngine)
    }

    fn messages(content: &str) -> Vec<String> {
        validate_src(content)
            .into_iter()
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn unknown_target_field_is_flagged_when_driver_resolves() {
        let msgs = messages("target(name = \"t\", driver = \"exec\", bogus = 1)\n");
        assert!(
            msgs.iter().any(|m| m.contains("unknown field `bogus`")),
            "expected unknown-field error, got {msgs:?}"
        );
    }

    #[test]
    fn known_target_and_driver_fields_are_not_flagged() {
        // `name`/`driver` are base fields; `cmd`/`verbose` are exec driver fields.
        let msgs = messages(
            "target(name = \"t\", driver = \"exec\", cmd = \"echo hi\", verbose = True)\n",
        );
        assert!(msgs.is_empty(), "expected no diagnostics, got {msgs:?}");
    }

    #[test]
    fn unknown_target_field_is_silent_when_driver_unresolved() {
        // No driver → the extra key could be a valid driver field, so stay silent.
        let msgs = messages("target(name = \"t\", maybe_driver_field = 1)\n");
        assert!(
            msgs.is_empty(),
            "must not guess unknown fields without a driver, got {msgs:?}"
        );
        // An unknown driver is equally unresolvable.
        let msgs = messages("target(name = \"t\", driver = \"nope\", x = 1)\n");
        assert!(msgs.is_empty(), "unknown driver → silent, got {msgs:?}");
    }

    #[test]
    fn wrong_type_on_driver_field_is_flagged() {
        // `cmd` is a string; an int literal is a type mismatch.
        let msgs = messages("target(name = \"t\", driver = \"exec\", cmd = 5)\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("`cmd` expects string, got int")),
            "expected type mismatch on cmd, got {msgs:?}"
        );
    }

    #[test]
    fn a_string_outside_a_closed_set_is_flagged_by_its_value() {
        let src = |v: &str| {
            format!("target(name = \"t\", driver = \"exec\", cmd = \"c\", workdir = {v})\n")
        };
        let msgs = messages(&src("\"root\""));
        assert!(
            msgs.iter()
                .any(|m| m.contains(r#"`workdir` expects "caller" | "tree_root", got "root""#)),
            "{msgs:?}"
        );
        // An accepted literal is clean; a non-string still names its kind.
        assert!(messages(&src("\"tree_root\"")).is_empty());
        assert!(
            messages(&src("1"))
                .iter()
                .any(|m| m.contains(r#"expects "caller" | "tree_root", got int"#))
        );
    }

    /// A closed set inside a dict of structs is checked too, and the message
    /// names the path to the bad literal.
    #[test]
    fn a_closed_set_nested_in_a_dict_of_structs_is_flagged() {
        let src = |v: &str| {
            format!("target(name = \"t\", driver = \"exec\", cmd = \"c\", variants = {v})\n")
        };
        let msgs = messages(&src(r#"{"v": {"buildmode": "bogus"}}"#));
        assert!(
            msgs.iter().any(|m| m.starts_with("`variants` expects")
                && m.ends_with(r#"got map (`v.buildmode`: "bogus")"#)),
            "{msgs:?}"
        );
        assert!(messages(&src(r#"{"v": {"buildmode": "pie"}}"#)).is_empty());
    }

    /// A dict naming a union member by its tag is judged by that member, as
    /// evaluation judges it: the member taking any dict does not hide a key
    /// the named member lacks. A dict naming no member goes to that one.
    #[test]
    fn a_dict_naming_a_tagged_member_is_judged_by_it() {
        let src = |v: &str| {
            format!("target(name = \"t\", driver = \"exec\", cmd = \"c\", tagged = {v})\n")
        };
        let msgs = messages(&src(r#"{"kind": "a", "bogus": "x"}"#));
        assert!(
            msgs.iter().any(|m| m.starts_with("`tagged` expects")
                && m.ends_with("got map (`bogus`: unknown field)")),
            "{msgs:?}"
        );
        assert!(messages(&src(r#"{"kind": "a", "hosts": ["h"]}"#)).is_empty());
        assert!(messages(&src(r#"{"kind": "b", "bogus": "x"}"#)).is_empty());
    }

    #[test]
    fn wrong_type_on_base_field_is_flagged_without_driver() {
        // `name` is a base field (string) — checkable even with no driver resolved.
        let msgs = messages("target(name = 1)\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("`name` expects string, got int")),
            "expected type mismatch on name, got {msgs:?}"
        );
    }

    #[test]
    fn non_literal_value_is_not_type_checked() {
        // A concatenation has no statically-known type → no false positive.
        // `cmd` is supplied so this doesn't also trip the missing-required check.
        let msgs =
            messages("target(name = PREFIX + \"_t\", driver = \"exec\", cmd = \"echo hi\")\n");
        assert!(
            msgs.is_empty(),
            "non-literal value must be skipped, got {msgs:?}"
        );
    }

    #[test]
    fn provider_state_unknown_field_is_flagged() {
        let msgs = messages("provider_state(provider = \"go\", bogus = True)\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("unknown field `bogus`") && m.contains("`go` provider")),
            "expected unknown provider-state field, got {msgs:?}"
        );
    }

    #[test]
    fn provider_state_wrong_type_is_flagged() {
        // `go_codegen_root` is a bool; a string literal is a mismatch.
        let msgs = messages("provider_state(provider = \"go\", go_codegen_root = \"yes\")\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("`go_codegen_root` expects bool, got string")),
            "expected type mismatch, got {msgs:?}"
        );
    }

    #[test]
    fn provider_state_valid_call_is_clean() {
        let msgs = messages("provider_state(provider = \"go\", go_codegen_root = True)\n");
        assert!(msgs.is_empty(), "expected no diagnostics, got {msgs:?}");
    }

    #[test]
    fn missing_required_driver_field_is_flagged() {
        // `exec` requires `cmd`; the driver is selected but `cmd` is absent.
        let msgs = messages("target(name = \"t\", driver = \"exec\")\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("missing required field `cmd`") && m.contains("`exec` driver")),
            "expected missing-required error for cmd, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_driver_field_is_silent_when_driver_unresolved() {
        // No driver selected → the driver's required fields are unknown, so no
        // missing-required error for them (only the base `name` field is checked).
        let msgs = messages("target(name = \"t\")\n");
        assert!(
            msgs.is_empty(),
            "must not guess required driver fields without a driver, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_base_field_is_flagged() {
        // `name` is always required, driver or not.
        let msgs = messages("target(driver = \"exec\", cmd = \"echo hi\")\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("missing required field `name`")),
            "expected missing-required error for name, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_field_is_silent_with_kwargs_splat() {
        // A `**kwargs`-style splat could supply `cmd` at runtime — stay silent.
        let msgs = messages("target(name = \"t\", driver = \"exec\", **extra)\n");
        assert!(
            msgs.is_empty(),
            "a splat argument must suppress the missing-required check, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_field_is_silent_with_args_splat() {
        // A bare `*args` splat is the same shape as `**kwargs` here.
        let msgs = messages("target(name = \"t\", driver = \"exec\", *extra)\n");
        assert!(
            msgs.is_empty(),
            "a positional splat must also suppress the missing-required check, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_driver_field_is_silent_for_unknown_driver() {
        // An unresolvable driver name is just as unknowable as no driver at
        // all — the unknown-key check already stays silent here (see
        // `unknown_target_field_is_silent_when_driver_unresolved`); the
        // missing-required check must too.
        let msgs = messages("target(name = \"t\", driver = \"nope\")\n");
        assert!(
            msgs.is_empty(),
            "must not guess required fields for an unresolvable driver, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_field_on_shadowed_base_field_reports_once() {
        // `shadow`'s required `name` field collides with the base `name`
        // field; omitting `name` entirely must produce exactly one
        // missing-required diagnostic for it, not one per source.
        let msgs = messages("target(driver = \"shadow\")\n");
        let name_msgs: Vec<_> = msgs
            .iter()
            .filter(|m| m.contains("missing required field `name`"))
            .collect();
        assert_eq!(
            name_msgs.len(),
            1,
            "expected exactly one missing-required diagnostic for the shadowed field, got {msgs:?}"
        );
    }

    #[test]
    fn missing_required_field_on_multiline_call_anchors_on_callee_token() {
        // The diagnostic must land on the `target` token (line 0), regardless
        // of which line the call's arguments span.
        let content = "target(\n    name = \"t\",\n    driver = \"exec\",\n)\n";
        let diags = validate_src(content);
        let d = diags
            .iter()
            .find(|d| d.message.contains("missing required field `cmd`"))
            .expect("missing-cmd diagnostic");
        assert_eq!(
            d.range.start.line, 0,
            "must anchor on the `target` token line"
        );
        assert_eq!(d.range.start.character, 0);
        assert_eq!(d.range.end.character, "target".len() as u32);
    }

    #[test]
    fn missing_required_field_fires_inside_list_comprehension() {
        // The AST walk covers comprehension bodies, not just top-level calls.
        let msgs = messages("y = [target(name = str(i), driver = \"exec\") for i in [1, 2]]\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("missing required field `cmd`")),
            "expected missing-required to fire inside a list comprehension, got {msgs:?}"
        );
    }

    #[test]
    fn provider_state_missing_provider_is_flagged() {
        let msgs = messages("provider_state(bogus = 1)\n");
        assert!(
            msgs.iter()
                .any(|m| m.contains("missing required field `provider`")),
            "expected missing-required error for provider, got {msgs:?}"
        );
    }

    #[test]
    fn diagnostic_range_targets_the_offending_token() {
        // The unknown-key squiggle must land on the key, not the whole call.
        let content = "target(name = \"t\", driver = \"exec\", bogus = 1)\n";
        let diags = validate_src(content);
        let d = diags
            .iter()
            .find(|d| d.message.contains("bogus"))
            .expect("bogus diagnostic");
        let start = content.find("bogus").unwrap() as u32;
        assert_eq!(d.range.start.line, 0);
        assert_eq!(d.range.start.character, start);
        assert_eq!(d.range.end.character, start + "bogus".len() as u32);
        assert_eq!(d.severity, Some(DiagnosticSeverity::ERROR));
    }

    #[test]
    fn list_with_non_literal_element_is_not_type_checked() {
        // labels accepts string | list[string]; a list containing a variable can't
        // be fully typed, so it must be skipped rather than mis-flagged. `cmd` is
        // supplied so this doesn't also trip the missing-required check.
        let msgs = messages(
            "target(name = \"t\", driver = \"exec\", cmd = \"echo hi\", labels = [\"a\", X])\n",
        );
        assert!(
            msgs.is_empty(),
            "partial list must be skipped, got {msgs:?}"
        );
    }

    #[test]
    fn wrong_type_list_field_is_flagged() {
        // labels is string | list[string]; an int literal matches neither.
        let msgs = messages("target(name = \"t\", driver = \"exec\", labels = 3)\n");
        assert!(
            msgs.iter().any(|m| m.contains("`labels` expects")),
            "expected labels type mismatch, got {msgs:?}"
        );
    }

    /// A call that the builtin checks would flag twice — `bogus` is no field of
    /// `target` or the `exec` driver, and the driver's required `cmd` is absent.
    /// Shared by the shadowing tests so each one is provably non-vacuous: with
    /// no shadowing binding it produces both diagnostics
    /// (`an_unrelated_binding_does_not_suppress_validation`).
    const FLAGGED_TARGET_CALL: &str = "target(name = \"t\", driver = \"exec\", bogus = 1)\n";

    #[test]
    fn locally_defined_target_macro_is_not_validated() {
        // The buffer defines its own `target`, taking `**kwargs`: `bogus` is a
        // legitimate key there and `cmd` is no requirement of it. Checking the
        // call against the builtin's schema would underline working code.
        let msgs = messages(&format!(
            "def target(name, **kwargs):\n    pass\n\n{FLAGGED_TARGET_CALL}"
        ));
        assert!(
            msgs.is_empty(),
            "a locally-defined `target` is not the builtin, got {msgs:?}"
        );
    }

    #[test]
    fn loaded_target_macro_is_not_validated() {
        // Same, via `load(...)` — including the aliased form, where the local
        // name is what the call site uses.
        let msgs = messages(&format!(
            "load(\"//lib\", \"target\")\n\n{FLAGGED_TARGET_CALL}"
        ));
        assert!(
            msgs.is_empty(),
            "a loaded `target` is not the builtin, got {msgs:?}"
        );

        let msgs = messages(&format!(
            "load(\"//lib\", target = \"my_target\")\n\n{FLAGGED_TARGET_CALL}"
        ));
        assert!(
            msgs.is_empty(),
            "an aliased loaded `target` is not the builtin, got {msgs:?}"
        );
    }

    #[test]
    fn assigned_provider_state_is_not_validated() {
        // A plain rebinding shadows the builtin just as a `def` does. Without
        // the binding this reports the builtin's missing required `provider`
        // (`provider_state_missing_provider_is_flagged`).
        let msgs = messages("provider_state = my_fn\n\nprovider_state(bogus = 1)\n");
        assert!(
            msgs.is_empty(),
            "a rebound `provider_state` is not the builtin, got {msgs:?}"
        );
    }

    #[test]
    fn an_unrelated_binding_does_not_suppress_validation() {
        // Shadowing is per-name: binding `foo` must not silence `target`. Also
        // pins that the shadowing tests above are not vacuous — the very same
        // call is flagged here.
        let msgs = messages(&format!(
            "def foo(a, **kwargs):\n    pass\n\n{FLAGGED_TARGET_CALL}"
        ));
        assert!(
            msgs.iter().any(|m| m.contains("unknown field `bogus`")),
            "unrelated bindings must not disable the unknown-key check, got {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.contains("missing required field `cmd`")),
            "unrelated bindings must not disable the missing-required check, got {msgs:?}"
        );
    }
}
