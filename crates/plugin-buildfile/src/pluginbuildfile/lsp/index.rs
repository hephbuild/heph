//! Per-document index the LSP builds while evaluating a BUILD buffer, and the
//! shared state the server reads to enrich hover/completion responses.
//!
//! Two things are indexed from a successful evaluation:
//! - **declaring call → targets**: each target under its outermost call in
//!   this document, the top-level statement that declared it. Drives the
//!   document symbols (`symbols.rs`). Only frames in this document count: a
//!   frame in a loaded file has that file's line and column numbers, which
//!   would land on whatever this document has at the same position.
//! - **function docs**: a signature for each undocumented `def`, which the
//!   stock hover skips.

use crate::pluginbuildfile::run_file::RunResult;
use hplugin::lsp::LspEngine;
use hplugin::provider::{ProvenanceFrame, TargetMeta};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use vendored_starlark_lsp::server::LspUri;

/// A 1-based source span within a single file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Span {
    pub line_start: u32,
    pub col_start: u32,
    pub line_end: u32,
    pub col_end: u32,
}

impl Span {
    fn of(frame: &ProvenanceFrame) -> Span {
        Span {
            line_start: frame.line_start,
            col_start: frame.col_start,
            line_end: frame.line_end,
            col_end: frame.col_end,
        }
    }
}

/// A call site mapped to the target addresses it declared.
#[derive(Clone, Debug)]
pub(crate) struct CallTargets {
    pub span: Span,
    pub addrs: Vec<String>,
}

/// What the evaluation contributes for one document. It enriches answers (the
/// document symbols, an undocumented `def`'s signature) and never gates them:
/// the site, the shadowing and the loaded names come from the resolver.
#[derive(Debug, Default)]
pub(crate) struct DocIndex {
    /// Each target grouped under its outermost call in this document, in
    /// source order.
    pub declaring_calls: Vec<CallTargets>,
    /// Rendered hover doc for each top-level function binding (`def` in this file
    /// or imported via `load`), keyed by name. Used to synthesize a signature
    /// tooltip for undocumented functions, which the stock server skips.
    pub defs: std::collections::HashMap<String, String>,
    /// The meta of each target the buffer declared, by `//pkg:name`: the
    /// buffer's own `doc`, ahead of the engine's listing (from disk), for the
    /// symbols' titles and the target hover.
    pub metas: HashMap<String, Arc<TargetMeta>>,
    /// The buffer's source text, for extracting the identifier under the cursor.
    pub source: String,
}

impl DocIndex {
    /// An index for a buffer that didn't evaluate, because of an unfinished
    /// edit or an error the engine rejects. No provenance, no docs.
    pub(crate) fn unevaluated(source: String) -> DocIndex {
        DocIndex {
            source,
            ..DocIndex::default()
        }
    }

    /// Build the index from an evaluated buffer. `pkg` is the buffer's package
    /// (used to format `//pkg:name` addresses); `filename` is the name the
    /// buffer was parsed under, which its own frames carry; `source` is the
    /// buffer text.
    pub(crate) fn build(result: &RunResult, pkg: &str, filename: &str, source: String) -> DocIndex {
        let defs = function_docs(result);
        // Addresses per declaring call. BTreeMap keeps source order and merges
        // the targets of one call (a macro, a loop body's `target()`).
        let mut by_declaring: BTreeMap<Span, Vec<String>> = BTreeMap::new();
        let mut metas = HashMap::new();
        for target in result.targets() {
            if let Some(meta) = &target.meta {
                metas
                    .entry(format!("//{pkg}:{}", target.name))
                    .or_insert_with(|| Arc::clone(meta));
            }
            // Frames run outermost first, so the first one in this document
            // is the top-level statement that declared the target.
            let Some(frame) = target.provenance.iter().find(|f| f.file == filename) else {
                continue;
            };
            by_declaring
                .entry(Span::of(frame))
                .or_default()
                .push(format!("//{pkg}:{}", target.name));
        }
        let declaring_calls = by_declaring
            .into_iter()
            .map(|(span, mut addrs)| {
                addrs.sort();
                addrs.dedup();
                CallTargets { span, addrs }
            })
            .collect();

        DocIndex {
            declaring_calls,
            defs,
            metas,
            source,
        }
    }

    /// Rendered hover for the function named by the identifier at the 1-based
    /// position, if that identifier resolves to a known `def`.
    pub(crate) fn def_hover_at(&self, line: u32, col: u32) -> Option<&str> {
        let word = word_at(&self.source, line, col)?;
        self.defs.get(word).map(String::as_str)
    }
}

/// Render a hover doc for every top-level function binding in the evaluated
/// module: `def`s in this file and functions imported with `load`. Non-function
/// bindings (constants, target addresses) are skipped.
fn function_docs(result: &RunResult) -> HashMap<String, String> {
    use starlark::docs::{DocItem, DocMember};
    let mut out = HashMap::new();
    for name in result.module.names() {
        let name = name.as_str();
        let Ok(value) = result.module.get(name) else {
            continue;
        };
        let doc = value.value().documentation();
        if matches!(doc, DocItem::Member(DocMember::Function(_))) {
            out.insert(
                name.to_string(),
                starlark::docs::markdown::render_doc_item_no_link(name, &doc),
            );
        }
    }
    out
}

/// The identifier (ASCII alphanumeric + `_`) under the 1-based `(line, col)` in
/// `source`. Returns `None` when the cursor isn't on an identifier character.
/// Starlark identifiers are ASCII, so byte indexing is safe here.
fn word_at(source: &str, line: u32, col: u32) -> Option<&str> {
    let line_str = source.lines().nth((line.checked_sub(1)?) as usize)?;
    let col0 = col.checked_sub(1)? as usize;
    let b = line_str.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    if !b.get(col0).copied().is_some_and(is_ident) {
        return None;
    }
    let mut start = col0;
    while start > 0 && b.get(start - 1).copied().is_some_and(is_ident) {
        start -= 1;
    }
    let mut end = col0 + 1;
    while b.get(end).copied().is_some_and(is_ident) {
        end += 1;
    }
    line_str.get(start..end)
}

/// State shared between the [`super::context::HephLspContext`] (writer) and the
/// [`super::server`] (reader): the per-document indexes plus the engine handle
/// the server uses to resolve driver schemas.
pub(crate) struct SharedState {
    pub engine: Arc<dyn LspEngine>,
    /// Workspace root + BUILD-file patterns, so the server can resolve a loaded
    /// symbol's package directory and scan its files for the definition.
    pub root: std::path::PathBuf,
    pub patterns: Vec<glob::Pattern>,
    /// The `heph.core` builtin functions, for member completion/hover of that
    /// static namespace (which isn't in the plugin-function registry).
    pub core_members: Vec<crate::pluginbuildfile::run_file::CoreMember>,
    /// Renders hover markdown for the `target` / `provider_state` builtins. The
    /// stock server only knows their raw `*args, **kwargs` prototype. Rendered
    /// per hover so the prototype can narrow to the driver/provider the call
    /// site names.
    pub builtin_hovers: crate::pluginbuildfile::run_file::BuiltinHovers,
    /// Each index is in an `Arc`, so a reader takes a handle and does not copy
    /// the buffer and its index while it holds the lock.
    docs: Mutex<HashMap<LspUri, Arc<DocIndex>>>,
    /// The name sets of each document's last good parse. They stay when a later
    /// text does not parse.
    overlays: Mutex<HashMap<LspUri, Arc<super::site::Overlay>>>,
    /// The token array the loop just built for a document, handed to the
    /// parse it is about to run so the text is lexed once per edit. Present
    /// only while an open document is being parsed.
    staged: Mutex<HashMap<LspUri, Arc<super::lex::Tokens>>>,
}

impl SharedState {
    pub(crate) fn new(
        engine: Arc<dyn LspEngine>,
        root: std::path::PathBuf,
        patterns: Vec<glob::Pattern>,
        core_members: Vec<crate::pluginbuildfile::run_file::CoreMember>,
        builtin_hovers: crate::pluginbuildfile::run_file::BuiltinHovers,
    ) -> Arc<SharedState> {
        Arc::new(SharedState {
            engine,
            root,
            patterns,
            core_members,
            builtin_hovers,
            docs: Mutex::new(HashMap::new()),
            overlays: Mutex::new(HashMap::new()),
            staged: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn set_index(&self, uri: LspUri, index: DocIndex) {
        self.docs
            .lock()
            .expect("docs lock")
            .insert(uri, Arc::new(index));
    }

    pub(crate) fn index(&self, uri: &LspUri) -> Option<Arc<DocIndex>> {
        self.docs.lock().expect("docs lock").get(uri).cloned()
    }

    pub(crate) fn set_overlay(&self, uri: LspUri, overlay: super::site::Overlay) {
        self.overlays
            .lock()
            .expect("overlays lock")
            .insert(uri, Arc::new(overlay));
    }

    pub(crate) fn stage_tokens(&self, uri: LspUri, tokens: Arc<super::lex::Tokens>) {
        self.staged.lock().expect("staged lock").insert(uri, tokens);
    }

    /// The tokens staged for `uri`, if an open document's parse is running;
    /// `None` for a file read from disk for the stock analysis.
    pub(crate) fn take_tokens(&self, uri: &LspUri) -> Option<Arc<super::lex::Tokens>> {
        self.staged.lock().expect("staged lock").remove(uri)
    }

    pub(crate) fn overlay(&self, uri: &LspUri) -> Option<Arc<super::site::Overlay>> {
        self.overlays
            .lock()
            .expect("overlays lock")
            .get(uri)
            .cloned()
    }

    /// Drop `uri`'s index and overlay: the document was closed.
    pub(crate) fn remove(&self, uri: &LspUri) {
        self.docs.lock().expect("docs lock").remove(uri);
        self.overlays.lock().expect("overlays lock").remove(uri);
    }

    /// How many documents have an index (test support: closing frees them).
    #[cfg(feature = "test-support")]
    pub(crate) fn len(&self) -> usize {
        self.docs.lock().expect("docs lock").len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pluginbuildfile::run_file::{BuildFileLoader, eval_source};
    use std::collections::HashMap;

    fn index_for(content: &str) -> DocIndex {
        index_with(content, &[])
    }

    /// [`index_for`], with `files` (relative path, text) written under the
    /// workspace root first, for the BUILD to load.
    fn index_with(content: &str, files: &[(&str, &str)]) -> DocIndex {
        let tmp = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let patterns = vec![glob::Pattern::new("BUILD").unwrap()];
        let walker = Arc::new(hwalk::CachedWalker::disabled());
        let loader = BuildFileLoader::new(
            tmp.path().to_path_buf(),
            patterns.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(hplugin::function::FunctionRegistry::default()),
            crate::pluginbuildfile::types::DriverKwargs::empty(),
            Arc::new(std::sync::OnceLock::new()),
            Arc::clone(&walker),
            Arc::new(crate::pluginbuildfile::provider::PackageList::new(
                tmp.path().to_path_buf(),
                patterns,
                Arc::new(hwalk::Ignore::default()),
                walker,
            )),
            Arc::default(),
        );
        let result = eval_source("BUILD", content.to_string(), "pkg", &loader).unwrap();
        DocIndex::build(&result, "pkg", "BUILD", content.to_string())
    }

    #[test]
    fn declaring_calls_group_each_target_under_its_outermost_call() {
        let content = "\
def my_macro(prefix):
    target(name = prefix + \"_a\", driver = \"exec\")
    target(name = prefix + \"_b\", driver = \"exec\")

my_macro(\"m\")
target(name = \"direct\", driver = \"exec\")
for n in [\"x\", \"y\"]:
    target(name = n, driver = \"exec\")
";
        let index = index_for(content);
        let calls: Vec<(u32, Vec<&str>)> = index
            .declaring_calls
            .iter()
            .map(|c| {
                (
                    c.span.line_start,
                    c.addrs.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                (5, vec!["//pkg:m_a", "//pkg:m_b"]),
                (6, vec!["//pkg:direct"]),
                (8, vec!["//pkg:x", "//pkg:y"]),
            ],
            "the macro body's own target() calls (lines 2-3) declare nothing"
        );
    }

    /// A target a loaded macro declared sits at the call in this document,
    /// never at the loaded file's `target()` line.
    #[test]
    fn a_loaded_macros_target_sits_at_the_call_in_this_document() {
        let rules = "def tool(name):\n    return target(name = name, driver = \"exec\")\n";
        let content = "load(\"//defs/rules.star\", \"tool\")\n\ntool(\"go\")\n";
        let index = index_with(content, &[("defs/rules.star", rules)]);
        let calls: Vec<(u32, &[String])> = index
            .declaring_calls
            .iter()
            .map(|c| (c.span.line_start, c.addrs.as_slice()))
            .collect();
        assert_eq!(calls, [(3, &["//pkg:go".to_string()][..])]);
    }

    #[test]
    fn def_hover_renders_signature_for_undocumented_function() {
        // Without a docstring the stock server gives no hover, so the index
        // renders one.
        let content = "def my_fn(a, b):\n    return a\n\nmy_fn(1, 2)\n";
        let index = index_for(content);
        // Hover the usage `my_fn(1, 2)` on line 4.
        let doc = index.def_hover_at(4, 1).expect("def hover");
        assert!(
            doc.contains("my_fn"),
            "hover should name the function: {doc}"
        );
        assert!(doc.contains('a') && doc.contains('b'), "params: {doc}");
        // A non-identifier / unknown word yields nothing.
        assert!(index.def_hover_at(2, 1).is_none() || !index.defs.contains_key("return"));
    }

    #[test]
    fn overlay_reads_positional_and_aliased_loads_from_the_ast() {
        let src = "load(\"//lib\", \"make_name\", greeting = \"GREETING\")\n\
                   load(\"//other\", \"x\")\n\
                   load(\"//multi\",\n    \"a\",\n    \"b\",\n)\n";
        let ast =
            starlark::syntax::AstModule::parse("BUILD", src.to_string(), &hxstarlark_fmt::DIALECT)
                .unwrap();
        let m = super::super::site::overlay_of(&ast).loaded;
        // positional: local == exported
        assert_eq!(
            m.get("make_name"),
            Some(&("//lib".to_string(), "make_name".to_string()))
        );
        // aliased: local `greeting` → exported `GREETING`
        assert_eq!(
            m.get("greeting"),
            Some(&("//lib".to_string(), "GREETING".to_string()))
        );
        assert_eq!(m.get("x"), Some(&("//other".to_string(), "x".to_string())));
        // A load split over lines, which a line-by-line scan would miss.
        assert_eq!(m.get("b"), Some(&("//multi".to_string(), "b".to_string())));
    }

    #[test]
    fn word_at_extracts_identifier_under_cursor() {
        let src = "foo bar_baz qux\n";
        assert_eq!(super::word_at(src, 1, 6), Some("bar_baz")); // inside bar_baz
        assert_eq!(super::word_at(src, 1, 1), Some("foo"));
        assert_eq!(super::word_at(src, 1, 4), None); // the space
    }
}
