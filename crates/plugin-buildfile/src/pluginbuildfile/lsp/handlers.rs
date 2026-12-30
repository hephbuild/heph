//! The site-kind table: for each [`Site`] kind, what completion offers, what
//! hover shows, where definition jumps, and what happens to the stock
//! analysis's items — under one merge policy.
//!
//! **Merge policy.** Wherever heph controls or knows the answer for sure
//! (keyword names, driver and provider names, plugin namespaces and members,
//! addresses, load paths and symbols) heph is authoritative and replaces the
//! stock answer, for completion, hover and definition alike; the stock answer
//! passes through only where heph cannot know (free expressions, locals). One
//! site prepends instead: the keyword names of a call to a loaded, local or
//! global function whose parameters heph can read come first, the stock items
//! (values a positional argument could take) after them. A field's string
//! value is decided by the field's type: its string literals replace the stock
//! items, anything else passes them through. Every
//! heph completion item carries a text edit over the site's token, a
//! `filterText` matching what the editor compares against, one kind per site
//! kind, Markdown documentation and a `sortText` of `0_<name>`; heph filters by
//! prefix itself, dedupes by label, and the response is always an array marked
//! complete.
//!
//! The renderers and item builders here moved from the old response proxy;
//! they gained the resolver's [`Site`] as input instead of re-scanning text.

use super::context::HephLspContext;
use super::index::SharedState;
use super::lex::{self, Bracket, Kind, NO_LINK, Tok, Tokens};
use super::position::{self, Encoding};
use super::site::{ArgCall, Builtin, Call, CallArg, Quote, Site, Str};
use crate::pluginbuildfile::provider::{DriverSource, build_files_in_dir};
use crate::pluginbuildfile::run_file::{parse_build_file, resolve_load_target, target_base_fields};
use crate::pluginbuildfile::scripted::{self, ScriptedPlugin};
use crate::pluginbuildfile::types::{self, DriverKwargs};
use crate::pluginbuildfile::{DEFAULT_INDENT, build_file_indent_from_options};
use hplugin::driver::{DriverSchema, DriverSchemas};
use hplugin::function::STATIC_NAMESPACES;
use hplugin::lsp::LspEngine;
use hplugin::provider::{StateSchema, TargetMeta};
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, Hover, HoverContents,
    LocationLink, MarkupContent, MarkupKind, Position, Range, TextEdit,
};
use starlark::syntax::AstModule;
use std::collections::{HashMap, HashSet};
use std::ops::Range as Bytes;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vendored_starlark_lsp::server::LspUri;
use vendored_starlark_lsp::uri::file_path_to_uri;

/// The drivers and providers, read once per server start.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    pub drivers: Vec<String>,
    pub driver_schemas: DriverSchemas,
    /// The drivers' `heph.types.<driver>.Kwargs`, built once per server start
    /// from `driver_schemas`: the handlers read them, and the context's
    /// evaluation picks them up when the snapshot lands.
    pub driver_source: DriverSource,
    pub providers: Vec<String>,
    pub provider_schemas: HashMap<String, StateSchema>,
    /// The Starlark plugins whose top level fails, which no engine build
    /// finds: it evaluates none.
    pub plugin_errors: Vec<super::plugin_errors::FileError>,
}

impl Registry {
    pub(crate) fn snapshot(engine: &dyn LspEngine) -> Registry {
        let driver_schemas = engine.driver_schemas();
        let drivers = driver_schemas.keys().cloned().collect();
        let driver_source = DriverSource::fixed(driver_schemas.clone());
        // Built here, on the snapshot's thread: the first handler or
        // evaluation to ask would otherwise build it on the loop.
        let _built = driver_source.kwargs();
        let providers = engine.provider_names();
        let provider_schemas = providers
            .iter()
            .filter_map(|p| engine.provider_state_schema(p).map(|s| (p.clone(), s)))
            .collect();
        let plugin_errors = super::plugin_errors::of_evaluation(
            &engine.function_registry(),
            &driver_source
                .kwargs()
                .unwrap_or_else(|_| DriverKwargs::empty()),
            engine.root(),
        );
        Registry {
            plugin_errors,
            drivers,
            driver_schemas,
            driver_source,
            providers,
            provider_schemas,
        }
    }

    /// The drivers' `Kwargs`: none before the snapshot lands.
    fn kwargs(&self) -> Arc<DriverKwargs> {
        // A fixed source never fails; an empty set stands in if it did.
        self.driver_source
            .kwargs()
            .unwrap_or_else(|_| DriverKwargs::empty())
    }
}

/// What happens to the stock analysis's answer at a site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Merge {
    /// heph's answer is the whole answer.
    Replace,
    /// The stock answer, untouched.
    PassThrough,
    /// heph's items ranked first, the stock ones after them ([`prepend`]).
    Prepend,
    /// Decided by the field's type ([`field_value`]): heph's items when it
    /// has literals matching the prefix, which replace the stock ones;
    /// otherwise the stock answer, untouched. Never both.
    ByField,
}

/// The stock column of the site table.
pub(crate) fn merge_for(site: &Site) -> Merge {
    match site {
        Site::None | Site::Callee { .. } => Merge::PassThrough,
        Site::ArgKey { .. } => Merge::Prepend,
        Site::FieldValue { .. } => Merge::ByField,
        _ => Merge::Replace,
    }
}

/// Everything a handler reads.
pub(crate) struct Ctx<'a> {
    pub text: &'a str,
    pub tokens: &'a Tokens,
    pub uri: &'a LspUri,
    pub encoding: Encoding,
    pub registry: &'a Registry,
    pub shared: &'a SharedState,
    pub listing: &'a HephLspContext,
}

impl Ctx<'_> {
    fn range(&self, r: &Bytes<usize>) -> Range {
        Range::new(
            position::to_position(self.text, r.start, self.encoding),
            position::to_position(self.text, r.end, self.encoding),
        )
    }

    fn path(&self) -> Option<&Path> {
        match self.uri {
            LspUri::File(p) => Some(p),
            _ => None,
        }
    }

    fn package(&self) -> String {
        self.path()
            .map(|p| pkg_of(&self.shared.root, p))
            .unwrap_or_default()
    }

    /// The selected driver's schema, when the call names one that resolves.
    fn driver(&self, call: &Call) -> Option<(&str, &DriverSchema)> {
        let name = call.selected.as_deref()?;
        self.registry
            .driver_schemas
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
    }

    fn provider(&self, call: &Call) -> Option<(&str, &StateSchema)> {
        let name = call.selected.as_deref()?;
        self.registry
            .provider_schemas
            .get_key_value(name)
            .map(|(k, v)| (k.as_str(), v))
    }

    /// The Starlark plugin this document is a module of, with its plugin
    /// path, when it is one: its `load()`s resolve inside the plugin.
    fn plugin_module(&self) -> Option<(Arc<ScriptedPlugin>, String)> {
        let registry = self.shared.engine.function_registry();
        let (plugin, path) = scripted::module_at(&registry, self.path()?)?;
        Some((Arc::clone(plugin), path.to_owned()))
    }
}

// ---------------------------------------------------------------------------
// Completion.
// ---------------------------------------------------------------------------

/// One heph candidate before the conventions are applied.
struct Candidate {
    label: String,
    detail: Option<String>,
    doc: String,
    /// What replaces the edit range (before quoting).
    insert: String,
}

fn markdown(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    })
}

/// The kind every item of a site carries.
fn item_kind(site: &Site) -> CompletionItemKind {
    match site {
        Site::TargetKey { .. } | Site::StateKey { .. } | Site::ArgKey { .. } => {
            CompletionItemKind::FIELD
        }
        Site::DriverValue { .. } | Site::ProviderValue { .. } | Site::FieldValue { .. } => {
            CompletionItemKind::ENUM_MEMBER
        }
        Site::PluginNamespace { .. } => CompletionItemKind::MODULE,
        Site::PluginMember { .. } | Site::LoadSymbol { .. } => CompletionItemKind::FUNCTION,
        Site::Address { .. } => CompletionItemKind::REFERENCE,
        Site::LoadPath { .. } => CompletionItemKind::FILE,
        Site::None | Site::Callee { .. } => CompletionItemKind::TEXT,
    }
}

/// The heph completion items for a site, conventions applied.
pub(crate) fn items(site: &Site, ctx: &Ctx<'_>) -> Vec<CompletionItem> {
    let (candidates, edit, value): (Vec<Candidate>, Bytes<usize>, Option<&Str>) = match site {
        // Not a replace site: its items come from `prepend` / `field_value`,
        // which also see the stock ones.
        Site::None | Site::Callee { .. } | Site::FieldValue { .. } => return Vec::new(),
        Site::TargetKey { call, edit, .. } => (target_keys(call, ctx), edit.clone(), None),
        Site::StateKey { call, edit, .. } => (state_keys(call, ctx), edit.clone(), None),
        Site::ArgKey { call, edit, .. } => (
            callee_params(&call.callee, ctx)
                .map(|params| arg_keys(call, params))
                .unwrap_or_default(),
            edit.clone(),
            None,
        ),
        Site::DriverValue { value, .. } => (
            ctx.registry
                .drivers
                .iter()
                .map(|d| Candidate {
                    label: d.clone(),
                    detail: Some("driver".to_string()),
                    doc: ctx
                        .registry
                        .driver_schemas
                        .get(d)
                        .map(|s| driver_doc(d, s))
                        .unwrap_or_default(),
                    insert: d.clone(),
                })
                .collect(),
            value.edit.clone(),
            Some(value),
        ),
        Site::ProviderValue { value, .. } => (
            ctx.registry
                .providers
                .iter()
                .map(|p| Candidate {
                    label: p.clone(),
                    detail: Some("provider".to_string()),
                    doc: ctx
                        .registry
                        .provider_schemas
                        .get(p)
                        .map(|s| provider_doc(p, s))
                        .unwrap_or_default(),
                    insert: p.clone(),
                })
                .collect(),
            value.edit.clone(),
            Some(value),
        ),
        Site::PluginNamespace { edit, .. } => (namespaces(ctx), edit.clone(), None),
        Site::PluginMember {
            plugin, path, edit, ..
        } => (members(plugin, path, ctx), edit.clone(), None),
        Site::Address { value } => (
            addresses(&value.prefix, ctx),
            value.edit.clone(),
            Some(value),
        ),
        Site::LoadPath { value } => (
            load_paths(&value.prefix, ctx),
            value.edit.clone(),
            Some(value),
        ),
        Site::LoadSymbol { path, value } => {
            (load_symbols(path, ctx), value.edit.clone(), Some(value))
        }
    };
    render(site, candidates, edit, value, ctx)
}

/// The keyword-argument completion of a call to a function whose parameters
/// heph can read (an `ArgKey` site): its unwritten parameters first, each
/// inserting `name = `, then the stock items. Where the callee's parameters
/// are unknown the stock answer passes through untouched; where they are
/// known, heph's list replaces the stock parameter items (which neither rank
/// nor, for a loaded or global callee, drop the keywords already written).
pub(crate) fn prepend(
    site: &Site,
    ctx: &Ctx<'_>,
    stock: Vec<CompletionItem>,
) -> Vec<CompletionItem> {
    let Site::ArgKey { call, edit, .. } = site else {
        return stock;
    };
    let Some(params) = callee_params(&call.callee, ctx) else {
        return stock;
    };
    let mut out = render(site, arg_keys(call, params), edit.clone(), None, ctx);
    out.extend(
        stock
            .into_iter()
            .filter(|i| i.kind != Some(CompletionItemKind::PROPERTY))
            .map(|mut i| {
                if i.sort_text.is_none() {
                    i.sort_text = Some(format!("1_{}", i.label));
                }
                i
            }),
    );
    out
}

/// The value completion of a `target(` / `provider_state(` field's string (a
/// `FieldValue` site): the literals its type accepts, replacing the stock
/// items, which offer nothing inside a string. A field with no literals, or
/// none matching the prefix, passes the stock answer through untouched.
///
/// A literal that cannot be inserted verbatim between quotes (one holding a
/// quote, a backslash or a control character) is not offered, and neither is
/// the empty one (`""`, which a parser may accept as "unset"): it would show
/// as a blank item.
pub(crate) fn field_value(
    site: &Site,
    ctx: &Ctx<'_>,
    stock: Vec<CompletionItem>,
) -> Vec<CompletionItem> {
    let Site::FieldValue { call, key, value } = site else {
        return stock;
    };
    let key = key.as_str();
    let field = match call.callee {
        Builtin::ProviderState => ctx
            .provider(call)
            .and_then(|(_, s)| s.fields.iter().find(|f| f.name == key))
            .map(|f| (f.ty.clone(), f.doc.clone())),
        _ => target_base_fields()
            .into_iter()
            .find(|f| f.name == key)
            .map(|f| (f.ty, f.doc))
            .or_else(|| {
                let (_, schema) = ctx.driver(call)?;
                let f = schema.fields.iter().find(|f| f.name == key)?;
                Some((f.ty.clone(), f.doc.clone()))
            }),
    };
    let Some((ty, doc)) = field else {
        return stock;
    };
    let rendered = ty.render();
    let candidates = ty
        .literals()
        .into_iter()
        .filter(|l| {
            !l.is_empty()
                && !l
                    .chars()
                    .any(|c| matches!(c, '"' | '\'' | '\\') || c.is_control())
        })
        .map(|l| Candidate {
            label: l.to_string(),
            detail: Some(format!("{key}: {rendered}")),
            doc: field_doc(key, &rendered, &doc, false),
            insert: l.to_string(),
        })
        .collect();
    let out = render(site, candidates, value.edit.clone(), Some(value), ctx);
    if out.is_empty() { stock } else { out }
}

/// `candidates` as completion items under the conventions: prefix-filtered,
/// deduped by label, sorted, each with its text edit over `edit`.
fn render(
    site: &Site,
    candidates: Vec<Candidate>,
    edit: Bytes<usize>,
    value: Option<&Str>,
    ctx: &Ctx<'_>,
) -> Vec<CompletionItem> {
    let prefix = site.prefix().unwrap_or("");
    // What the editor compares `filterText` against: the edit range's text up
    // to the cursor, which for an unterminated string starts at its quote.
    let lead = value
        .filter(|v| v.quote == Quote::Open)
        .and_then(|v| {
            let quote_end = v.token.start + ctx.text.get(v.token.clone())?.find(['"', '\''])? + 1;
            ctx.text.get(v.edit.start..quote_end)
        })
        .unwrap_or("");
    let quote = value
        .and_then(|v| ctx.text.get(v.token.clone()))
        .and_then(|t| t.chars().find(|c| *c == '"' || *c == '\''))
        .unwrap_or('"');
    let range = ctx.range(&edit);
    let kind = item_kind(site);
    let mut seen = HashSet::new();
    let mut out: Vec<CompletionItem> = candidates
        .into_iter()
        .filter(|c| c.label.starts_with(prefix))
        .filter(|c| seen.insert(c.label.clone()))
        .map(|c| {
            let new_text = match value.map(|v| v.quote) {
                Some(Quote::Open) | Some(Quote::Absent) if needs_quotes(site) => {
                    format!("{quote}{}{quote}", c.insert)
                }
                _ => c.insert,
            };
            CompletionItem {
                filter_text: Some(format!("{lead}{}", c.label)),
                sort_text: Some(format!("0_{}", c.label)),
                kind: Some(kind),
                detail: c.detail,
                documentation: (!c.doc.is_empty()).then(|| markdown(c.doc)),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text })),
                label: c.label,
                ..Default::default()
            }
        })
        .collect();
    out.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
    out
}

/// Whether an unquoted or half-quoted value is inserted with its quotes.
fn needs_quotes(site: &Site) -> bool {
    matches!(
        site,
        Site::DriverValue { .. }
            | Site::ProviderValue { .. }
            | Site::FieldValue { .. }
            | Site::Address { .. }
            | Site::LoadPath { .. }
            | Site::LoadSymbol { .. }
    )
}

fn field_doc(name: &str, ty: &str, doc: &str, required: bool) -> String {
    let mut md = format!("```python\n{name}: {ty}\n```");
    if required {
        md.push_str("\n\nRequired.");
    }
    if !doc.is_empty() {
        md.push_str("\n\n");
        md.push_str(doc);
    }
    md
}

fn field_candidate(name: &str, ty: &str, doc: &str, ctx_name: &str, required: bool) -> Candidate {
    let detail = if required {
        format!("{ctx_name}: {ty} (required)")
    } else {
        format!("{ctx_name}: {ty}")
    };
    Candidate {
        label: name.to_string(),
        detail: Some(detail),
        doc: field_doc(name, ty, doc, required),
        insert: format!("{name} = "),
    }
}

/// `target(` keys: the base fields plus the selected driver's, minus the keys
/// already present.
fn target_keys(call: &Call, ctx: &Ctx<'_>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = target_base_fields()
        .iter()
        .map(|f| field_candidate(&f.name, &f.ty.render(), &f.doc, "target", f.required))
        .collect();
    if let Some((driver, schema)) = ctx.driver(call) {
        out.extend(
            schema
                .fields
                .iter()
                .map(|f| field_candidate(&f.name, &f.ty.render(), &f.doc, driver, f.required)),
        );
    }
    out.retain(|c| !call.keys.contains(&c.label));
    out
}

/// `provider_state(` keys: the base `provider` key, then the selected
/// provider's schema, minus the keys already present.
fn state_keys(call: &Call, ctx: &Ctx<'_>) -> Vec<Candidate> {
    let mut out = vec![field_candidate(
        "provider",
        "string",
        "Provider whose state this sets.",
        "provider_state",
        true,
    )];
    if let Some((provider, schema)) = ctx.provider(call) {
        out.extend(
            schema
                .fields
                .iter()
                .map(|f| field_candidate(&f.name, &f.ty.render(), &f.doc, provider, f.required)),
        );
    }
    out.retain(|c| !call.keys.contains(&c.label));
    out
}

/// A parameter a call can pass by keyword.
struct Param {
    name: String,
    /// How it is declared: `out_dir = None`, `abs: bool = False`.
    sig: String,
    required: bool,
    doc: String,
}

/// An `ArgKey` call's candidates: the callee's parameters not yet written.
fn arg_keys(call: &ArgCall, params: Vec<Param>) -> Vec<Candidate> {
    params
        .into_iter()
        .filter(|p| !call.keys.contains(&p.name))
        .map(|p| {
            let mut doc = format!("```python\n{}\n```", p.sig);
            if p.required {
                doc.push_str("\n\nRequired.");
            }
            if !p.doc.is_empty() {
                doc.push_str("\n\n");
                doc.push_str(&p.doc);
            }
            Candidate {
                detail: Some(if p.required {
                    format!("{}: parameter (required)", call.callee)
                } else {
                    format!("{}: parameter", call.callee)
                }),
                doc,
                insert: format!("{} = ", p.name),
                label: p.name,
            }
        })
        .collect()
}

/// The keyword-usable parameters of the function `name` names in the current
/// document, read without the document having to parse: a local `def` from
/// the tokens; a loaded name through its `load` (from the tokens) to the
/// loaded file's `def`, read from disk; otherwise a documented global. `None`
/// when heph cannot tell which function it is.
fn callee_params(name: &str, ctx: &Ctx<'_>) -> Option<Vec<Param>> {
    if let Some(params) = def_params(ctx.text, ctx.tokens, name) {
        return Some(params);
    }
    if let Some((path, exported)) = load_binding(ctx.text, ctx.tokens, name) {
        return load_files(&path, ctx).iter().find_map(|f| {
            let text = std::fs::read_to_string(f).ok()?;
            def_params(&text, &lex::lex(&text), &exported)
        });
    }
    use starlark::docs::{DocItem, DocMember};
    let DocItem::Member(DocMember::Function(f)) = ctx.listing.doc_global(name)? else {
        return None;
    };
    let any = starlark::typing::Ty::any();
    Some(
        f.params
            .pos_or_named
            .iter()
            .chain(&f.params.named_only)
            .map(|p| {
                let mut sig = p.name.clone();
                if p.typ != any {
                    sig.push_str(&format!(": {}", p.typ));
                }
                if let Some(d) = &p.default_value {
                    sig.push_str(&format!(" = {d}"));
                }
                Param {
                    name: p.name.clone(),
                    sig,
                    required: p.default_value.is_none(),
                    doc: p
                        .docs
                        .as_ref()
                        .map(|d| d.summary.clone())
                        .unwrap_or_default(),
                }
            })
            .collect(),
    )
}

/// The parameters of the first `def name(…)` in `tokens`, `*args`,
/// `**kwargs` and the bare `*` / `/` markers left out. `None` when there is no
/// such `def`, or its parameter list is unclosed (no reliable end).
fn def_params(text: &str, tokens: &Tokens, name: &str) -> Option<Vec<Param>> {
    let toks = &tokens.toks;
    let at = toks.windows(3).position(|w| {
        matches!(w, [d, n, p] if d.kind == Kind::Keyword
            && text.get(d.range()) == Some("def")
            && n.kind == Kind::Ident
            && text.get(n.range()) == Some(name)
            && p.kind == Kind::Open(Bracket::Round))
    })?;
    let open = at + 2;
    let close = toks.get(open)?.link;
    if close == NO_LINK {
        return None;
    }
    let close = close as usize;
    let mut params = Vec::new();
    let mut push = |from: usize, to: usize, defaulted: bool| {
        let (Some(first), Some(last)) =
            (toks.get(from), to.checked_sub(1).and_then(|l| toks.get(l)))
        else {
            return;
        };
        if from >= to || first.kind != Kind::Ident {
            return;
        }
        let (Some(name), Some(sig)) = (
            text.get(first.range()),
            text.get(first.start as usize..last.end as usize),
        ) else {
            return;
        };
        params.push(Param {
            name: name.to_string(),
            sig: sig.to_string(),
            required: !defaulted,
            doc: String::new(),
        });
    };
    let (mut depth, mut from, mut defaulted) = (0usize, open + 1, false);
    for j in open + 1..close {
        let Some(t) = toks.get(j) else { break };
        match t.kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Equal if depth == 0 => defaulted = true,
            Kind::Comma if depth == 0 => {
                push(from, j, defaulted);
                (from, defaulted) = (j + 1, false);
            }
            _ => {}
        }
    }
    push(from, close, defaulted);
    Some(params)
}

/// The `(load path, exported name)` a `load(…)` in `tokens` binds `name` to:
/// `load("p", "name")` or `load("p", name = "exported")`. Read from the
/// tokens, so an unclosed call or an error elsewhere in the file does not hide
/// it.
fn load_binding(text: &str, tokens: &Tokens, name: &str) -> Option<(String, String)> {
    let toks = &tokens.toks;
    let unquote = |t: &Tok| {
        text.get(t.range())
            .map(|s| s.trim_matches(['"', '\'']).to_string())
    };
    toks.windows(2)
        .enumerate()
        .filter(|(_, w)| {
            matches!(w, [l, p] if l.kind == Kind::Load && p.kind == Kind::Open(Bracket::Round))
        })
        .find_map(|(i, _)| {
            let args = toks.get(i + 2..)?;
            let path = args.first().filter(|t| t.kind == Kind::Str).and_then(unquote)?;
            // The load's arguments run to its closer, or, unclosed, to the
            // first token no argument list contains.
            let args = args.get(1..)?.iter().take_while(|t| {
                matches!(t.kind, Kind::Str | Kind::Ident | Kind::Equal | Kind::Comma | Kind::Comment)
            });
            let args: Vec<&Tok> = args.filter(|t| t.kind != Kind::Comment).collect();
            let exported = args.iter().enumerate().find_map(|(k, t)| match t.kind {
                // `"name"`, not the value of an `alias = "name"`.
                Kind::Str
                    if k.checked_sub(1)
                        .and_then(|p| args.get(p))
                        .is_none_or(|p| p.kind == Kind::Comma) =>
                {
                    unquote(t).filter(|s| s == name)
                }
                Kind::Ident if text.get(t.range()) == Some(name) => {
                    let equal = args.get(k + 1).is_some_and(|e| e.kind == Kind::Equal);
                    let value = args.get(k + 2).filter(|v| equal && v.kind == Kind::Str)?;
                    unquote(value)
                }
                _ => None,
            })?;
            Some((path, exported))
        })
}

fn driver_doc(name: &str, schema: &DriverSchema) -> String {
    let mut md = format!("**`{name}`** driver");
    if schema.fields.is_empty() {
        md.push_str("\n\nAccepts no config.");
    }
    for f in &schema.fields {
        let req = if f.required { " (required)" } else { "" };
        md.push_str(&format!("\n- `{}`: {}{req}", f.name, f.ty.render()));
        if !f.doc.is_empty() {
            md.push_str(&format!(" — {}", f.doc));
        }
    }
    md
}

fn provider_doc(name: &str, schema: &StateSchema) -> String {
    let mut md = format!("**`{name}`** provider state");
    for f in &schema.fields {
        let req = if f.required { " (required)" } else { "" };
        md.push_str(&format!("\n- `{}`: {}{req}", f.name, f.ty.render()));
        if !f.doc.is_empty() {
            md.push_str(&format!(" — {}", f.doc));
        }
    }
    md
}

/// `heph.` → the plugin namespaces plus heph's static ones (`core`, `types`).
fn namespaces(ctx: &Ctx<'_>) -> Vec<Candidate> {
    let registry = ctx.shared.engine.function_registry();
    let mut names: Vec<String> = registry.plugins().map(|(p, _)| p.to_string()).collect();
    names.extend(STATIC_NAMESPACES.iter().map(|n| n.to_string()));
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| Candidate {
            doc: format!("The `heph.{name}` namespace."),
            detail: Some("heph namespace".to_string()),
            insert: name.clone(),
            label: name,
        })
        .collect()
}

/// `heph.<plugin>.` → that plugin's functions (`heph.core.` → the builtins,
/// `heph.types.` → the type aliases and the driver namespaces,
/// `heph.types.<path>.` → that driver's `Kwargs` and the namespaces under it).
fn members(plugin: &str, path: &[String], ctx: &Ctx<'_>) -> Vec<Candidate> {
    if plugin == types::NAMESPACE {
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        return types_members(&ctx.registry.kwargs(), &path);
    }
    if plugin == "core" {
        return ctx
            .shared
            .core_members
            .iter()
            .map(|m| Candidate {
                label: m.name.clone(),
                detail: (!m.detail.is_empty()).then(|| m.detail.clone()),
                doc: m.doc.clone(),
                insert: m.name.clone(),
            })
            .collect();
    }
    let registry = ctx.shared.engine.function_registry();
    registry
        .plugins()
        .find(|(p, _)| *p == plugin)
        .map(|(_, fns)| {
            fns.iter()
                .map(|(name, rf)| Candidate {
                    label: name.clone(),
                    detail: Some(rf.signature.render(name)),
                    doc: function_doc(name, rf),
                    insert: name.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `heph.types.<path>.`: the flat aliases at the top, then `Kwargs` where
/// `path` names a driver, then the driver namespaces under `path`.
fn types_members(kwargs: &DriverKwargs, path: &[&str]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    if path.is_empty() {
        out.extend(types::aliases().iter().map(|a| Candidate {
            label: a.name.to_string(),
            detail: Some(a.expansion()),
            doc: a.markdown(),
            insert: a.name.to_string(),
        }));
    }
    if let Some(k) = kwargs.at(path) {
        out.push(Candidate {
            label: types::KWARGS.to_string(),
            detail: Some(format!("**kwargs of the `{}` driver", k.driver)),
            doc: k.markdown(),
            insert: types::KWARGS.to_string(),
        });
    }
    out.extend(kwargs.children(path).into_iter().map(|seg| Candidate {
        label: seg.to_string(),
        detail: Some("driver namespace".to_string()),
        doc: driver_namespace_doc(kwargs, path, seg),
        insert: seg.to_string(),
    }));
    out
}

/// The hover of `heph.types.<path>.<name>`: the same doc its completion item
/// carries ([`types_members`]).
fn types_member_doc(kwargs: &DriverKwargs, path: &[&str], name: &str) -> Option<String> {
    types_members(kwargs, path)
        .into_iter()
        .find(|c| c.label == name)
        .map(|c| c.doc)
}

/// The doc of the driver namespace `heph.types.<path>.<seg>`: its members.
fn driver_namespace_doc(kwargs: &DriverKwargs, path: &[&str], seg: &str) -> String {
    let mut full: Vec<&str> = path.to_vec();
    full.push(seg);
    let name = full.join(".");
    let mut members: Vec<String> = Vec::new();
    if kwargs.at(&full).is_some() {
        members.push(format!("`{}`", types::KWARGS));
    }
    members.extend(kwargs.children(&full).into_iter().map(|c| format!("`{c}`")));
    format!(
        "**`heph.{}.{name}`**\n\nA driver namespace. Members: {}.",
        types::NAMESPACE,
        members.join(", ")
    )
}

/// Target names declared in the open document: `name = "…"` keyword arguments.
fn names_in(text: &str, tokens: &Tokens) -> Vec<String> {
    let toks = &tokens.toks;
    toks.windows(3)
        .filter(|w| {
            matches!(
                w,
                [a, b, c] if a.kind == Kind::Ident
                    && text.get(a.range()) == Some("name")
                    && b.kind == Kind::Equal
                    && c.kind == Kind::Str
            )
        })
        .filter_map(|w| w.get(2))
        .filter_map(|c| text.get(c.start as usize + 1..(c.end as usize).saturating_sub(1)))
        .map(str::to_string)
        .collect()
}

/// `//…` → packages, then `//pkg:…` targets; `:…` → this package's targets.
fn addresses(prefix: &str, ctx: &Ctx<'_>) -> Vec<Candidate> {
    // A target with a doc shows its title as the detail and the doc as the
    // documentation; one without, what it always did.
    let target = |pkg: &str, n: &str, label: String, fallback: String| {
        let meta = target_meta(pkg, n, ctx);
        let meta = meta.as_deref();
        Candidate {
            doc: meta.and_then(|m| doc_markdown(m, n)).unwrap_or(fallback),
            detail: Some(
                meta.and_then(|m| doc_title(m, n))
                    .unwrap_or("target")
                    .to_string(),
            ),
            insert: label.clone(),
            label,
        }
    };
    if let Some(rel) = prefix.strip_prefix(':') {
        let pkg = ctx.package();
        let mut names = ctx.listing.list_targets(&pkg);
        names.extend(names_in(ctx.text, ctx.tokens));
        names.sort();
        names.dedup();
        return names
            .into_iter()
            .filter(|n| n.starts_with(rel))
            .map(|n| {
                target(
                    &pkg,
                    &n,
                    format!(":{n}"),
                    format!("Target `:{n}` in this package."),
                )
            })
            .collect();
    }
    let Some(rest) = prefix.strip_prefix("//") else {
        return Vec::new();
    };
    match rest.split_once(':') {
        Some((pkg, _)) => ctx
            .listing
            .list_targets(pkg)
            .into_iter()
            .map(|n| {
                target(
                    pkg,
                    &n,
                    format!("//{pkg}:{n}"),
                    format!("Target `//{pkg}:{n}`."),
                )
            })
            .collect(),
        None => ctx
            .listing
            .list_packages(rest)
            .into_iter()
            .map(|p| Candidate {
                doc: format!("Package `//{p}`."),
                detail: Some("package".to_string()),
                insert: format!("//{p}"),
                label: format!("//{p}"),
            })
            .collect(),
    }
}

/// `load("//…` → package paths.
fn load_paths(prefix: &str, ctx: &Ctx<'_>) -> Vec<Candidate> {
    // A plugin module loads the plugin's own modules, `//` its root.
    if let Some((plugin, current)) = ctx.plugin_module() {
        return plugin
            .module_paths()
            .filter(|p| *p != current)
            .map(|p| Candidate {
                doc: format!("Load plugin {:?}'s module `//{p}`.", plugin.name()),
                detail: Some("plugin module".to_string()),
                insert: format!("//{p}"),
                label: format!("//{p}"),
            })
            .collect();
    }
    let rest = prefix.strip_prefix("//").unwrap_or("");
    ctx.listing
        .list_packages(rest)
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(|p| Candidate {
            doc: format!("Load from package `//{p}`."),
            detail: Some("package".to_string()),
            insert: format!("//{p}"),
            label: format!("//{p}"),
        })
        .collect()
}

/// The files a load path names: every BUILD file of a package directory, or
/// the one file.
fn load_files(path: &str, ctx: &Ctx<'_>) -> Vec<PathBuf> {
    if let Some((plugin, current)) = ctx.plugin_module() {
        return plugin.load_file(&current, path).into_iter().collect();
    }
    let resolve = |p: &str| resolve_load_target(&ctx.shared.root, &ctx.package(), p).ok();
    // `//pkg:file.star` is how a load path is rendered for an auto-`load`
    // edit; on disk it is `//pkg/file.star`.
    let Some(resolved) = resolve(path).filter(|r| r.exists()).or_else(|| {
        let (pkg, file) = path.rsplit_once(':')?;
        resolve(&format!("{pkg}/{file}"))
    }) else {
        return Vec::new();
    };
    if resolved.is_dir() {
        build_files_in_dir(&resolved, &ctx.shared.patterns)
    } else {
        vec![resolved]
    }
}

/// The top-level `def`s of a parsed file, with their name spans' lines.
fn defs_in(ast: &AstModule) -> Vec<(String, u32)> {
    use starlark::syntax::ast::Stmt;
    let mut out = Vec::new();
    ast.statement().visit_stmt(|s| {
        if let Stmt::Def(def) = &s.node {
            let line = ast.file_span(def.name.span).resolve_span().begin.line as u32;
            out.push((def.name.node.ident.clone(), line));
        }
    });
    if let Stmt::Def(def) = &ast.statement().node {
        let line = ast.file_span(def.name.span).resolve_span().begin.line as u32;
        out.push((def.name.node.ident.clone(), line));
    }
    out
}

/// `load("…", "…` → the loaded file's exported `def`s. Read from that file's
/// own AST; the current file's is not consulted.
fn load_symbols(path: &str, ctx: &Ctx<'_>) -> Vec<Candidate> {
    load_files(path, ctx)
        .iter()
        .filter_map(|f| parse_build_file(f).ok())
        .flat_map(|ast| defs_in(&ast))
        .filter(|(name, _)| !name.starts_with('_'))
        .map(|(name, _)| Candidate {
            doc: format!("`{name}`, loaded from `{path}`."),
            detail: Some(format!("Load from {path}")),
            insert: name.clone(),
            label: name,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Hover.
// ---------------------------------------------------------------------------

/// The package and target name an address string names: `:name` in this
/// document's package, `//pkg:name` in `pkg`. Address args (`@k=v`) are not
/// part of the name. `None` for a bare package.
fn address_parts<'v>(literal: &'v str, ctx: &Ctx<'_>) -> Option<(String, &'v str)> {
    let (pkg, name) = match literal.strip_prefix("//") {
        Some(rest) => {
            let (pkg, name) = rest.split_once(':')?;
            (pkg.to_string(), name)
        }
        None => (ctx.package(), literal.strip_prefix(':')?),
    };
    let name = name.split_once('@').map_or(name, |(n, _)| n);
    (!name.is_empty()).then_some((pkg, name))
}

/// The meta of `//pkg:name`: the open buffer's evaluation when the buffer
/// declares it (its unsaved `doc`, or none), else the engine's listing.
fn target_meta(pkg: &str, name: &str, ctx: &Ctx<'_>) -> Option<Arc<TargetMeta>> {
    let addr = format!("//{pkg}:{name}");
    if pkg == ctx.package()
        && let Some(index) = ctx.shared.index(ctx.uri)
        && index
            .declaring_calls
            .iter()
            .any(|c| c.addrs.contains(&addr))
    {
        return index.metas.get(&addr).cloned();
    }
    ctx.listing.target_metas(pkg).get(name).cloned()
}

/// The title a target's doc gives it, when it has a doc: the symbols' and
/// the completion items' `detail`.
pub(crate) fn doc_title<'m>(meta: &'m TargetMeta, name: &'m str) -> Option<&'m str> {
    meta.doc
        .as_ref()
        .map(|_| TargetMeta::title(Some(meta), name))
}

/// The whole doc, title in bold then the body: a completion item's
/// documentation.
fn doc_markdown(meta: &TargetMeta, name: &str) -> Option<String> {
    let doc = meta.doc.as_ref()?;
    let title = TargetMeta::title(Some(meta), name);
    Some(if doc.body().is_empty() {
        format!("**{title}**")
    } else {
        format!("**{title}**\n\n{}", doc.body())
    })
}

/// How much of an attach pattern a hover shows before cutting it with `…`.
const PATTERN_SHOWN: usize = 40;

/// `//pkg:name`'s hover (`docs/LSP.md`, "Doc surfaces"): its title and
/// address, the doc's body, then its params and attach entries. `None` when
/// the target declares no meta at all.
fn target_hover_md(pkg: &str, name: &str, ctx: &Ctx<'_>) -> Option<String> {
    let meta = target_meta(pkg, name, ctx)?;
    let title = TargetMeta::title(Some(&meta), name);
    let mut md = format!("**{title}**  ·  `//{pkg}:{name}`");
    if let Some(body) = meta
        .doc
        .as_ref()
        .map(|d| d.body())
        .filter(|b| !b.is_empty())
    {
        md.push_str("\n\n");
        md.push_str(body);
    }
    let mut facts = Vec::new();
    if !meta.params.is_empty() {
        let params: Vec<String> = meta
            .params
            .iter()
            .map(|(p, decl)| match &decl.default {
                None => format!("`{p}` (required)"),
                Some(d) => format!("`{p}` (default `{d}`)"),
            })
            .collect();
        facts.push(format!("params: {}", params.join(", ")));
    }
    for entry in &meta.attach {
        let files: Vec<String> = entry.files().iter().map(|f| format!("`{f}`")).collect();
        let mut line = format!("attach: {}", files.join(", "));
        match entry.kind() {
            hplugin::provider::EntryKind::File => {}
            hplugin::provider::EntryKind::Line(n) => line.push_str(&format!("  ·  line {n}")),
            hplugin::provider::EntryKind::Pattern(p) => {
                let source = p.source();
                let shown = match source.char_indices().nth(PATTERN_SHOWN) {
                    Some((cut, _)) => format!("{}…", source.get(..cut).unwrap_or(source)),
                    None => source.to_string(),
                };
                line.push_str(&format!("  ·  pattern `{shown}`"));
            }
        }
        facts.push(line);
    }
    if !facts.is_empty() {
        md.push_str("\n\n---\n\n");
        md.push_str(&facts.join("  \n"));
    }
    Some(md)
}

/// The hover on a `target(name = "…")` value: the target's doc, when it has
/// a meta. Anything else at a field value is the stock hover's.
pub(crate) fn name_hover(site: &Site, ctx: &Ctx<'_>) -> Option<Hover> {
    let Site::FieldValue { call, key, value } = site else {
        return None;
    };
    if call.callee != Builtin::Target || key != "name" || value.content.is_empty() {
        return None;
    }
    let md = target_hover_md(&ctx.package(), &value.content, ctx)?;
    Some(hover_markdown(md, Some(ctx.range(&value.token))))
}

fn hover_markdown(value: String, range: Option<Range>) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range,
    }
}

/// heph's hover for a site, or `None` when it has nothing to say there.
pub(crate) fn hover(site: &Site, ctx: &Ctx<'_>) -> Option<Hover> {
    let (md, range) = match site {
        Site::Address { value } => {
            let (pkg, name) = address_parts(&value.content, ctx)?;
            (target_hover_md(&pkg, name, ctx)?, value.token.clone())
        }
        Site::None | Site::PluginNamespace { .. } => return None,
        Site::LoadPath { .. }
        | Site::LoadSymbol { .. }
        | Site::ArgKey { .. }
        | Site::FieldValue { .. } => return None,
        Site::Callee { call } => {
            let md = match call.callee {
                Builtin::ProviderState => {
                    ctx.shared.builtin_hovers.provider_state(ctx.provider(call))
                }
                _ => ctx.shared.builtin_hovers.target(ctx.driver(call)),
            };
            (md, call.callee_span.clone())
        }
        Site::DriverValue { value, .. } => {
            let name = value.content.as_str();
            let schema = ctx.registry.driver_schemas.get(name)?;
            (driver_doc(name, schema), value.token.clone())
        }
        Site::ProviderValue { value, .. } => {
            let name = value.content.as_str();
            let schema = ctx.registry.provider_schemas.get(name)?;
            (provider_doc(name, schema), value.token.clone())
        }
        Site::TargetKey { call, edit, .. } => {
            let name = ctx.text.get(edit.clone())?;
            let base = target_base_fields();
            let field = base
                .iter()
                .find(|f| f.name == name)
                .map(|f| field_doc(&f.name, &f.ty.render(), &f.doc, f.required))
                .or_else(|| {
                    let (_, schema) = ctx.driver(call)?;
                    let f = schema.fields.iter().find(|f| f.name == name)?;
                    Some(field_doc(&f.name, &f.ty.render(), &f.doc, f.required))
                })?;
            (field, edit.clone())
        }
        Site::StateKey { call, edit, .. } => {
            let name = ctx.text.get(edit.clone())?;
            let md = if name == "provider" {
                field_doc(
                    "provider",
                    "string",
                    "Provider whose state this sets.",
                    true,
                )
            } else {
                let (_, schema) = ctx.provider(call)?;
                let f = schema.fields.iter().find(|f| f.name == name)?;
                field_doc(&f.name, &f.ty.render(), &f.doc, f.required)
            };
            (md, edit.clone())
        }
        Site::PluginMember {
            plugin, path, edit, ..
        } => {
            let name = ctx.text.get(edit.clone())?;
            let md = if plugin == types::NAMESPACE {
                let path: Vec<&str> = path.iter().map(String::as_str).collect();
                types_member_doc(&ctx.registry.kwargs(), &path, name)?
            } else if plugin == "core" {
                ctx.shared
                    .core_members
                    .iter()
                    .find(|m| m.name == name)
                    .map(|m| m.doc.clone())?
            } else {
                let registry = ctx.shared.engine.function_registry();
                let rf = registry.get(plugin, name)?;
                function_doc(name, rf)
            };
            (md, edit.clone())
        }
    };
    Some(hover_markdown(md, Some(ctx.range(&range))))
}

/// The signature of an undocumented local `def`, which the stock hover skips.
pub(crate) fn def_fallback(ctx: &Ctx<'_>, offset: usize) -> Option<String> {
    let index = ctx.shared.index(ctx.uri)?;
    let at = position::newline_position(ctx.text, offset);
    index
        .def_hover_at(at.line + 1, at.character + 1)
        .map(str::to_string)
}

/// A plugin function's hover and completion doc: its signature rendered as a
/// Starlark `def` prototype (the stock renderer, so it reads like a local
/// `def`), then its doc.
fn function_doc(name: &str, rf: &hplugin::function::RegisteredFn) -> String {
    use starlark::docs::markdown::render_doc_item_no_link;
    use starlark::docs::{DocFunction, DocItem, DocMember, DocReturn, DocString, DocStringKind};
    let sig = &rf.signature;
    let item = DocItem::Member(DocMember::Function(DocFunction {
        docs: DocString::from_docstring(DocStringKind::Starlark, &rf.doc),
        params: doc_params(sig),
        ret: DocReturn {
            docs: None,
            typ: crate::pluginbuildfile::run_file::param_type_to_ty(&sig.returns),
        },
    }));
    render_doc_item_no_link(name, &item)
}

/// A plugin function's parameters as starlark's doc model, undocumented.
fn doc_params(sig: &hcore::htvalue::signature::FnSignature) -> starlark::docs::DocParams {
    use hcore::htvalue::signature::Param;
    use starlark::docs::{DocParam, DocParams};
    let ty = |p: &Param| crate::pluginbuildfile::run_file::param_type_to_ty(&p.ty);
    let to_param = |p: &Param| DocParam {
        name: p.name.to_string(),
        docs: None,
        typ: ty(p),
        default_value: p.default.as_ref().map(default_repr),
    };
    DocParams {
        pos_only: Vec::new(),
        pos_or_named: sig.positional.iter().map(to_param).collect(),
        args: sig.variadic.as_ref().map(|p| DocParam {
            name: p.name.to_string(),
            docs: None,
            typ: ty(p),
            default_value: None,
        }),
        named_only: sig.named.iter().map(to_param).collect(),
        kwargs: None,
    }
}

// ---------------------------------------------------------------------------
// Signature help.
// ---------------------------------------------------------------------------

/// Signature help for the call the cursor is an argument of, when its callee
/// is a registry function (`heph.<plugin>.<fn>(`: a Starlark plugin's or a
/// native one). The label reads like the hover's prototype; each parameter's
/// doc comes from the function's docstring `Args:` section, which is taken
/// out of the function's own doc. The active parameter is the keyword's when
/// one is written, else the positional slot (the variadic past the last);
/// with neither, it is past the last parameter, which highlights none.
pub(crate) fn signature_help(
    call: &CallArg,
    registry: &hplugin::function::FunctionRegistry,
    encoding: Encoding,
) -> Option<lsp_types::SignatureHelp> {
    use lsp_types::{ParameterInformation, ParameterLabel, SignatureHelp, SignatureInformation};
    use starlark::docs::{DocFunction, DocParam, DocString, DocStringKind};
    let [root, plugin, name] = call.callee.as_slice() else {
        return None;
    };
    if root != "heph" {
        return None;
    }
    let rf = registry.get(plugin, name)?;
    let sig = &rf.signature;
    let f = DocFunction::from_docstring(
        DocStringKind::Starlark,
        doc_params(sig),
        crate::pluginbuildfile::run_file::param_type_to_ty(&sig.returns),
        Some(&rf.doc),
    );
    let markdown = |d: &DocString| {
        let mut md = d.summary.clone();
        if let Some(details) = &d.details {
            md.push_str("\n\n");
            md.push_str(details);
        }
        Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: md,
        })
    };
    let units = |label: &str| position::to_position(label, label.len(), encoding).character;

    let mut label = format!("{name}(");
    let mut parameters = Vec::new();
    let mut push = |label: &mut String, text: String, p: Option<&DocParam>| {
        if !label.ends_with('(') {
            label.push_str(", ");
        }
        let start = units(label);
        label.push_str(&text);
        if let Some(p) = p {
            parameters.push(ParameterInformation {
                label: ParameterLabel::LabelOffsets([start, units(label)]),
                documentation: p.docs.as_ref().map(markdown),
            });
        }
    };
    let render = |p: &DocParam| match &p.default_value {
        Some(default) => format!("{}: {} = {default}", p.name, p.typ),
        None => format!("{}: {}", p.name, p.typ),
    };
    for p in &f.params.pos_or_named {
        push(&mut label, render(p), Some(p));
    }
    match &f.params.args {
        Some(p) => push(&mut label, format!("*{}: {}", p.name, p.typ), Some(p)),
        None if !f.params.named_only.is_empty() => push(&mut label, "*".to_string(), None),
        None => {}
    }
    for p in &f.params.named_only {
        push(&mut label, render(p), Some(p));
    }
    label.push_str(&format!(") -> {}", f.ret.typ));

    let variadic = f.params.args.as_ref().map(|_| f.params.pos_or_named.len());
    let active = match &call.keyword {
        Some(k) => f
            .params
            .pos_or_named
            .iter()
            .position(|p| &p.name == k)
            .or_else(|| {
                f.params
                    .named_only
                    .iter()
                    .position(|p| &p.name == k)
                    .map(|i| i + f.params.pos_or_named.len() + usize::from(variadic.is_some()))
            }),
        None if call.index < f.params.pos_or_named.len() => Some(call.index),
        None => variadic,
    };
    let active = active.unwrap_or(parameters.len()) as u32;
    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: f.docs.as_ref().map(markdown),
            parameters: Some(parameters),
            active_parameter: Some(active),
        }],
        active_signature: Some(0),
        active_parameter: Some(active),
    })
}

/// An htvalue default as a Starlark literal for a hover prototype.
fn default_repr(v: &hcore::htvalue::Value) -> String {
    use hcore::htvalue::Value;
    match v {
        Value::Null() => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Uint(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::String(s) => format!("{s:?}"),
        Value::Template(t) => format!("{:?}", t.text()),
        Value::List(xs) if xs.is_empty() => "[]".to_string(),
        Value::List(_) => "[...]".to_string(),
        Value::Map(m) if m.is_empty() => "{}".to_string(),
        Value::Map(_) => "{...}".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Definition.
// ---------------------------------------------------------------------------

fn link(origin: Range, path: &Path, line: u32) -> Option<LocationLink> {
    let target = Range::new(Position::new(line, 0), Position::new(line, 0));
    Some(LocationLink {
        origin_selection_range: Some(origin),
        target_uri: file_path_to_uri(path)?,
        target_range: target,
        target_selection_range: target,
    })
}

/// heph's definition for a site. `None` passes the stock answer through;
/// `Some(empty)` is heph saying there is nothing to jump to.
pub(crate) fn definition(site: &Site, ctx: &Ctx<'_>) -> Option<Vec<LocationLink>> {
    match site {
        Site::None | Site::ArgKey { .. } | Site::FieldValue { .. } => None,
        Site::Address { value } => Some(address_definition(value, ctx).into_iter().collect()),
        Site::LoadPath { value } => {
            let origin = ctx.range(&value.token);
            Some(
                load_files(&value.content, ctx)
                    .first()
                    .and_then(|f| link(origin, f, 0))
                    .into_iter()
                    .collect(),
            )
        }
        Site::LoadSymbol { path, value } => {
            let origin = ctx.range(&value.token);
            Some(
                symbol_definition(path, &value.content, origin, ctx)
                    .into_iter()
                    .collect(),
            )
        }
        Site::PluginMember {
            plugin, path, edit, ..
        } if path.is_empty() => Some(
            plugin_fn_definition(plugin, ctx.text.get(edit.clone()).unwrap_or(""), edit, ctx)
                .into_iter()
                .collect(),
        ),
        _ => Some(Vec::new()),
    }
}

/// A Starlark plugin function's definition: the `def` line in the plugin's
/// entry module, from the host's record of where each module's file is. A
/// native function has none.
fn plugin_fn_definition(
    plugin: &str,
    name: &str,
    edit: &Bytes<usize>,
    ctx: &Ctx<'_>,
) -> Option<LocationLink> {
    let registry = ctx.shared.engine.function_registry();
    let scripted = scripted::plugin_of(registry.get(plugin, name)?)?;
    let (file, line) = scripted.definition(name)?;
    link(
        ctx.range(edit),
        file,
        u32::try_from(line.saturating_sub(1)).ok()?,
    )
}

/// `//pkg:name` → the line of the call that declared the target, from
/// evaluating the package's BUILD files, else of its `name = "name"`;
/// `//pkg` → the BUILD file; `:name` → this package.
fn address_definition(value: &Str, ctx: &Ctx<'_>) -> Option<LocationLink> {
    let origin = ctx.range(&value.token);
    let literal = value.content.as_str();
    let (pkg, name) = if let Some(rest) = literal.strip_prefix("//") {
        match rest.split_once(':') {
            Some((p, n)) => (p.to_string(), Some(n)),
            None => (rest.to_string(), None),
        }
    } else {
        (ctx.package(), Some(literal.strip_prefix(':')?))
    };
    let dir = ctx.shared.root.join(&pkg);
    let files = build_files_in_dir(&dir, &ctx.shared.patterns);
    if let Some(name) = name {
        // The open document's text wins over the file on disk.
        let texts: Vec<(&PathBuf, String)> = files
            .iter()
            .filter_map(|file| {
                let text = match ctx.path() {
                    Some(open) if open == file.as_path() => Some(ctx.text.to_string()),
                    _ => std::fs::read_to_string(file).ok(),
                }?;
                Some((file, text))
            })
            .collect();
        // The call that declared it, from evaluation: it finds a target a
        // helper declares (`tool("go")`) or whose name is computed.
        for (file, text) in &texts {
            if let Some(line) = ctx.listing.declaring_line(file, text.clone(), &pkg, name) {
                return link(origin, file, line);
            }
        }
        // A file that does not evaluate still answers from its tokens.
        for (file, text) in &texts {
            if let Some(line) = target_line(text, name) {
                return link(origin, file, line);
            }
        }
    }
    files.first().and_then(|f| link(origin, f, 0))
}

/// The line of `name = "<name>"` in `text`, read from its tokens (so a file
/// that does not parse still answers).
fn target_line(text: &str, name: &str) -> Option<u32> {
    let tokens = super::lex::lex(text);
    tokens
        .toks
        .windows(3)
        .find(|w| {
            matches!(
                w,
                [a, b, c] if a.kind == Kind::Ident
                    && text.get(a.range()) == Some("name")
                    && b.kind == Kind::Equal
                    && c.kind == Kind::Str
                    && text.get(c.start as usize + 1..(c.end as usize).saturating_sub(1)) == Some(name)
            )
        })
        .and_then(|w| w.first())
        .map(|a| position::newline_position(text, a.start as usize).line)
}

/// A loaded symbol's definition: its `def` line, from the AST of each file the
/// load path names.
fn symbol_definition(path: &str, name: &str, origin: Range, ctx: &Ctx<'_>) -> Option<LocationLink> {
    load_files(path, ctx).iter().find_map(|f| {
        let ast = parse_build_file(f).ok()?;
        let line = defs_in(&ast).into_iter().find(|(n, _)| n == name)?.1;
        link(origin, f, line)
    })
}

/// Definition of a loaded name used outside its `load` statement: the `def`
/// line in whichever of the package's files defines it. The stock analysis
/// reads one file per package; heph merges them all.
pub(crate) fn loaded_definition(
    ctx: &Ctx<'_>,
    word: Bytes<usize>,
    loaded: &HashMap<String, (String, String)>,
) -> Option<LocationLink> {
    let local = ctx.text.get(word.clone())?;
    let (path, exported) = loaded.get(local)?;
    symbol_definition(path, exported, ctx.range(&word), ctx)
}

// ---------------------------------------------------------------------------
// Formatting (unchanged by the redesign).
// ---------------------------------------------------------------------------

/// The `textDocument/formatting` result: one whole-document edit, an empty list
/// when already formatted, or `null` when the formatter declines (parse error,
/// `heph:fmt skip-file`).
pub(crate) fn format(
    name: &str,
    source: &str,
    engine: &dyn LspEngine,
    encoding: Encoding,
) -> serde_json::Value {
    let indent = build_file_indent_from_options(&engine.provider_options("buildfile"))
        .unwrap_or(DEFAULT_INDENT);
    let Ok(formatted) = hxstarlark_fmt::format(
        name,
        source,
        hxstarlark_fmt::Config {
            indent_size: indent,
        },
    ) else {
        return serde_json::Value::Null;
    };
    if formatted == source {
        return serde_json::json!([]);
    }
    // The whole document, its end in the negotiated encoding.
    let range = Range {
        start: Position::new(0, 0),
        end: position::to_position(source, source.len(), encoding),
    };
    serde_json::to_value(vec![TextEdit {
        range,
        new_text: formatted,
    }])
    .unwrap_or(serde_json::Value::Null)
}

// ---------------------------------------------------------------------------
// Paths.
// ---------------------------------------------------------------------------

/// Package name for a BUILD-file path: its parent dir, workspace-relative,
/// forward-slashed (empty at the root).
pub(crate) fn pkg_of(root: &Path, path: &Path) -> String {
    let parent = path.parent().unwrap_or(path);
    pkg_of_dir(root, parent).unwrap_or_else(|| pkg_name(parent))
}

/// Package name for a package directory, as [`pkg_of`] names a BUILD file's;
/// `None` when `dir` is not under `root`.
pub(crate) fn pkg_of_dir(root: &Path, dir: &Path) -> Option<String> {
    dir.strip_prefix(root).ok().map(pkg_name)
}

fn pkg_name(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fmt;
    impl LspEngine for Fmt {
        fn root(&self) -> &Path {
            Path::new("/")
        }
        fn function_registry(&self) -> std::sync::Arc<hplugin::function::FunctionRegistry> {
            std::sync::Arc::default()
        }
        fn driver_schema(&self, _: &str) -> Option<DriverSchema> {
            None
        }
        fn driver_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn provider_state_schema(&self, _: &str) -> Option<StateSchema> {
            None
        }
        fn provider_options(&self, _: &str) -> hplugin::config::Options {
            hplugin::config::Options::default()
        }
        fn list_packages(&self, _: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn list_targets(&self, _: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn formatting_replaces_whole_document() {
        let edits = format(
            "BUILD",
            "target(name=\"a\",deps=[\"x\",\"y\"])\n",
            &Fmt,
            Encoding::Utf16,
        );
        let edits = edits.as_array().expect("edits");
        assert_eq!(edits.len(), 1, "one whole-document edit");
        assert_eq!(
            edits[0]["newText"],
            "target(\n    name = \"a\",\n    deps = [\"x\", \"y\"],\n)\n"
        );
        assert_eq!(
            edits[0]["range"]["start"],
            serde_json::json!({"line": 0, "character": 0})
        );
    }

    #[test]
    fn formatting_already_formatted_yields_no_edits() {
        assert_eq!(
            format("BUILD", "x = 1\n", &Fmt, Encoding::Utf16),
            serde_json::json!([])
        );
    }

    #[test]
    fn formatting_skip_directive_declines() {
        let out = format(
            "BUILD",
            "# heph:fmt skip-file\ntarget(  name=\"a\"  )\n",
            &Fmt,
            Encoding::Utf16,
        );
        assert!(
            out.is_null(),
            "skip-file directive must produce no edits: {out}"
        );
    }

    #[test]
    fn pkg_of_is_workspace_relative() {
        let root = Path::new("/ws");
        assert_eq!(pkg_of(root, Path::new("/ws/a/b/BUILD")), "a/b");
        assert_eq!(pkg_of(root, Path::new("/ws/BUILD")), "");
    }

    #[test]
    fn types_members_nest_by_driver_name_segment() {
        let kwargs = crate::pluginbuildfile::types::tests::test_kwargs();
        let labels = |path: &[&str]| -> Vec<String> {
            types_members(&kwargs, path)
                .into_iter()
                .map(|c| c.label)
                .collect()
        };
        let top = labels(&[]);
        let aliases: Vec<String> = types::aliases()
            .iter()
            .map(|a| a.name.to_string())
            .collect();
        assert_eq!(
            top.get(..aliases.len()),
            Some(aliases.as_slice()),
            "aliases first"
        );
        assert_eq!(
            top.get(aliases.len()..),
            Some(["bash", "buildfile", "oci"].map(String::from).as_slice()),
            "then each driver name's first segment, once"
        );
        assert_eq!(labels(&["bash"]), ["Kwargs"]);
        assert_eq!(
            labels(&["oci"]),
            ["Kwargs", "image"],
            "a driver that is also a namespace"
        );
        assert_eq!(labels(&["oci", "image"]), ["Kwargs"]);
        assert!(labels(&["nope"]).is_empty());
        assert!(labels(&["oci", "image", "Kwargs"]).is_empty());

        let hover = types_member_doc(&kwargs, &["oci", "image"], "Kwargs").expect("Kwargs hover");
        assert!(hover.contains("heph.types.oci.image.Kwargs"), "{hover}");
        assert!(
            hover.contains("- `base`: `None | str`"),
            "each key with its type: {hover}"
        );
        assert!(!hover.contains("`driver`"), "driver is not a key: {hover}");
        let ns = types_member_doc(&kwargs, &[], "oci").expect("namespace hover");
        assert!(ns.contains("`Kwargs`, `image`"), "{ns}");
        assert!(
            types_member_doc(&kwargs, &["bash"], "Deps").is_none(),
            "a flat alias lives at the top only"
        );
    }

    #[test]
    fn target_line_reads_tokens_of_a_broken_file() {
        let text = "x = (\ntarget(name = \"a\")\ntarget(name = \"util\", cmd = \n";
        assert_eq!(target_line(text, "util"), Some(2));
        assert_eq!(target_line(text, "nope"), None);
    }

    #[test]
    fn every_site_has_a_merge_policy() {
        let merge = |fixture: &str| {
            let o = fixture.find('│').expect("cursor marker");
            let text = fixture.replacen('│', "", 1);
            let tokens = lex::lex(&text);
            let doc = super::super::site::Doc {
                text: &text,
                tokens: &tokens,
                overlay: None,
                ast: super::super::site::AstState::Current,
            };
            let resolution = super::super::site::resolve(&doc, o);
            (resolution.site.kind(), merge_for(&resolution.site))
        };
        assert_eq!(merge_for(&Site::None), Merge::PassThrough);
        assert_eq!(
            merge("target(name = \"x\", driver = \"exec\", workdir = \"tr│\")\n"),
            ("field_value", Merge::ByField)
        );
        assert_eq!(
            merge("def f(alpha):\n    pass\n\nf(al│)\n"),
            ("arg_key", Merge::Prepend)
        );
        assert_eq!(
            merge("target(name = \"x\", driver = \"ex│\")\n"),
            ("driver_value", Merge::Replace)
        );
    }

    fn binding(src: &str, name: &str) -> Option<(String, String)> {
        load_binding(src, &lex::lex(src), name)
    }

    #[test]
    fn load_binding_reads_plain_and_aliased_symbols() {
        let src = "load(\"//p\", \"a\", b = \"c\")\nload(\"//q:f.star\", \"d\")\n";
        let bound = |p: &str, e: &str| Some((p.to_string(), e.to_string()));
        assert_eq!(binding(src, "a"), bound("//p", "a"));
        assert_eq!(binding(src, "b"), bound("//p", "c"), "the alias");
        assert_eq!(binding(src, "d"), bound("//q:f.star", "d"), "a later load");
        assert_eq!(binding(src, "c"), None, "an alias's value binds nothing");
        assert_eq!(binding(src, "ab"), None, "a near miss");
        assert_eq!(binding(src, "p"), None, "the path binds nothing");
        // Unclosed, and followed by more code.
        let open = "load(\"//p\", \"a\"\nx = a(\n";
        assert_eq!(binding(open, "a"), bound("//p", "a"));
        assert_eq!(binding("a(\"//p\", \"a\")\n", "a"), None, "not a load");
    }

    fn params(src: &str, name: &str) -> Option<Vec<(String, String, bool)>> {
        def_params(src, &lex::lex(src), name).map(|ps| {
            ps.into_iter()
                .map(|p| (p.name, p.sig, p.required))
                .collect()
        })
    }

    #[test]
    fn def_params_skips_variadics_and_reads_defaults() {
        let src = "def f(a, b: dict[str, int] = {}, *args, c = [1, 2], **kw):\n    pass\n";
        let p = |n: &str, s: &str, r: bool| (n.to_string(), s.to_string(), r);
        assert_eq!(
            params(src, "f"),
            Some(vec![
                p("a", "a", true),
                p("b", "b: dict[str, int] = {}", false),
                p("c", "c = [1, 2]", false),
            ])
        );
        assert_eq!(
            params("def g(*, k, /):\n    pass\n", "g"),
            Some(vec![p("k", "k", true)]),
            "bare markers are not parameters"
        );
        assert_eq!(params("def h():\n    pass\n", "h"), Some(Vec::new()));
        assert_eq!(params(src, "fx"), None, "a near miss");
        assert_eq!(params("f(a, b)\n", "f"), None, "a call is not a def");
        assert_eq!(
            params("def f(a, b\n", "f"),
            None,
            "unclosed: no reliable end"
        );
    }
}
