//! The site resolver: one classification of the cursor's position.
//! Completion, hover, definition and `--explain` all read it. It is computed
//! from the document's tokens and, for two name sets, its last good parse.
//!
//! The site kind depends only on what lies at or before the cursor. An error
//! after the cursor never changes the answer, and an error before it hides
//! only the bytes of its span. The resolver keeps a bracket stack over the
//! token array. So it knows the enclosing call, its callee and the keyword at
//! the cursor even while the call is unclosed and the file does not parse.
//!
//! **Extents.** A closed bracket's extent ends at its linked closer. An
//! unclosed bracket's extent is a guess. It ends at the first later line that
//! is indented no deeper than the opener's line and does not start with a
//! closer, or at EOF. Blank lines, and lines that begin inside a string or a
//! comment, are skipped. At top level, the extent ends at the next column-0
//! line. Every feature reads the present keys and the selected driver from the
//! extent. A guessed extent is reported as `degraded: call_extent_guessed`.
//!
//! **The AST overlay.** Two name sets come from the AST, because tokens cannot
//! give them. One is the names the file rebinds: a local `def target` disables
//! heph's schema everywhere. The other is each loaded name with its file. They
//! hold no positions, so a set from the last good parse can be stale but never
//! points at the wrong place.

use super::lex::{Bracket, ErrorKind, Kind, NO_LINK, Tok, Tokens, line_end, line_start};
use crate::pluginbuildfile::ast::bound_names;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// The name sets the last good parse contributes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Overlay {
    /// Every name the file binds (`def`s and parameters, assignments, loop
    /// variables, `load` imports), flat: bound anywhere counts everywhere.
    pub rebound: HashSet<String>,
    /// Each loaded local name → (load path, exported name).
    pub loaded: HashMap<String, (String, String)>,
}

/// The overlay of a parsed module: its bound names and its `load` imports.
pub(crate) fn overlay_of(ast: &starlark::syntax::AstModule) -> Overlay {
    use starlark::syntax::ast::Stmt;
    let rebound = bound_names(ast).into_iter().map(str::to_string).collect();
    let mut loaded = HashMap::new();
    let mut add = |s: &starlark::syntax::ast::AstStmt| {
        if let Stmt::Load(load) = &s.node {
            for arg in &load.args {
                loaded.insert(
                    arg.local.node.ident.clone(),
                    (load.module.node.clone(), arg.their.node.clone()),
                );
            }
        }
    };
    add(ast.statement());
    ast.statement().visit_stmt(&mut add);
    Overlay { rebound, loaded }
}

/// Whether the file rebinds `name` (`def target(...)`, `target = …`, a
/// `load` of it): heph's schema for that builtin does not apply. Shared by the
/// resolver and the diagnostics, so the two never disagree.
pub(crate) fn is_rebound(overlay: Option<&Overlay>, name: &str) -> bool {
    overlay.is_some_and(|o| o.rebound.contains(name))
}

/// How far the overlay is from the current text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AstState {
    /// The current text parsed.
    Current,
    /// The current text does not parse; the overlay is from a version this
    /// many edits behind.
    Stale { behind: i32 },
    /// No version of the document has parsed yet.
    Absent,
}

/// A heph builtin call the resolver recognises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    Target,
    ProviderState,
    Load,
}

impl Builtin {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Builtin::Target => "target",
            Builtin::ProviderState => "provider_state",
            Builtin::Load => "load",
        }
    }

    fn of(name: &str) -> Option<Builtin> {
        match name {
            "target" => Some(Builtin::Target),
            "provider_state" => Some(Builtin::ProviderState),
            _ => None,
        }
    }
}

/// The enclosing (or hovered) builtin call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Call {
    pub callee: Builtin,
    pub callee_span: Range<usize>,
    /// Byte offset of the `(`.
    pub open: usize,
    /// Where the extent ends (exclusive).
    pub end: usize,
    /// `Some(line)` when the extent was guessed; the 0-based line it stopped
    /// at.
    pub guessed: Option<u32>,
    /// The keyword arguments present in the extent (the one under the cursor
    /// excluded).
    pub keys: Vec<String>,
    /// The `driver = "…"` (for `target`) or `provider = "…"` (for
    /// `provider_state`) string literal in the extent, if any.
    pub selected: Option<String>,
}

/// The enclosing call to any other function named by a plain identifier
/// (`my_rule(`, `glob(`; not `x.f(` and not a `def`'s own parameter list).
/// The handler finds the parameters of the function: the resolver reads tokens
/// only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArgCall {
    pub callee: String,
    /// `Some(line)` when the extent was guessed, as for [`Call::guessed`].
    pub guessed: Option<u32>,
    /// The keyword arguments present in the extent (the one under the cursor
    /// excluded).
    pub keys: Vec<String>,
}

/// How the value being completed is quoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Quote {
    /// No string yet: `driver = │` or `driver = ex│`.
    Absent,
    /// An unterminated string: `driver = "ex│`.
    Open,
    /// A closed string: `driver = "ex│"`.
    Closed,
}

impl Quote {
    fn name(self) -> &'static str {
        match self {
            Quote::Absent => "absent",
            Quote::Open => "open",
            Quote::Closed => "closed",
        }
    }
}

/// A string (or not-yet-string) value at the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Str {
    /// The bytes a completion replaces: the content of a closed string; for an
    /// unterminated one, the opening quote (and prefix letter) through the run
    /// of characters valid for the site; for no string yet, the identifier
    /// typed so far (or nothing).
    pub edit: Range<usize>,
    /// The whole token: the closed string with its quotes, the error span of
    /// an unterminated one, or the identifier.
    pub token: Range<usize>,
    /// The content before the cursor.
    pub prefix: String,
    /// The whole content (closed strings: between the quotes; unterminated:
    /// the valid run).
    pub content: String,
    pub quote: Quote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Site {
    None,
    /// The `target` / `provider_state` identifier of a call.
    Callee {
        call: Call,
    },
    DriverValue {
        call: Call,
        value: Str,
    },
    ProviderValue {
        call: Call,
        value: Str,
    },
    /// The string value of any other keyword directly inside `target(` /
    /// `provider_state(`: `workdir = "tr│"`. heph completes it only when the
    /// field's type has literals, which only the handlers know. For any other
    /// field, the answer is the same as for `None`.
    FieldValue {
        call: Call,
        key: String,
        value: Str,
    },
    /// A keyword-name position inside `target(`.
    TargetKey {
        call: Call,
        edit: Range<usize>,
        prefix: String,
    },
    /// A keyword-name position inside `provider_state(`.
    StateKey {
        call: Call,
        edit: Range<usize>,
        prefix: String,
    },
    /// A keyword-name position inside a call to any other plain-named
    /// function.
    ArgKey {
        call: ArgCall,
        edit: Range<usize>,
        prefix: String,
    },
    /// After `heph.`.
    PluginNamespace {
        edit: Range<usize>,
        prefix: String,
    },
    /// After `heph.<plugin>.`, or on the function name. Under `heph.types`
    /// also deeper, in a driver namespace: `heph.types.oci.image.│` has
    /// `path` `["oci", "image"]`.
    PluginMember {
        plugin: String,
        /// The segments between the plugin and the member; empty but under
        /// `heph.types`.
        path: Vec<String>,
        edit: Range<usize>,
        prefix: String,
    },
    /// A `//pkg:name` or `:name` string.
    Address {
        value: Str,
    },
    /// The first argument of `load(`.
    LoadPath {
        value: Str,
    },
    /// A later string argument of `load(`.
    LoadSymbol {
        path: String,
        value: Str,
    },
}

impl Site {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Site::None => "none",
            Site::Callee { .. } => "callee",
            Site::DriverValue { .. } => "driver_value",
            Site::ProviderValue { .. } => "provider_value",
            Site::FieldValue { .. } => "field_value",
            Site::TargetKey { .. } => "target_key",
            Site::StateKey { .. } => "state_key",
            Site::ArgKey { .. } => "arg_key",
            Site::PluginNamespace { .. } => "plugin_namespace",
            Site::PluginMember { .. } => "plugin_member",
            Site::Address { .. } => "address",
            Site::LoadPath { .. } => "load_path",
            Site::LoadSymbol { .. } => "load_symbol",
        }
    }

    pub(crate) fn call(&self) -> Option<&Call> {
        match self {
            Site::Callee { call }
            | Site::DriverValue { call, .. }
            | Site::ProviderValue { call, .. }
            | Site::FieldValue { call, .. }
            | Site::TargetKey { call, .. }
            | Site::StateKey { call, .. } => Some(call),
            _ => None,
        }
    }

    /// The keyword argument the cursor sits in the value of.
    pub(crate) fn keyword(&self) -> Option<&str> {
        match self {
            Site::DriverValue { .. } => Some("driver"),
            Site::ProviderValue { .. } => Some("provider"),
            Site::FieldValue { key, .. } => Some(key),
            _ => None,
        }
    }

    /// The text before the cursor that completion filters by.
    pub(crate) fn prefix(&self) -> Option<&str> {
        match self {
            Site::None | Site::Callee { .. } => None,
            Site::DriverValue { value, .. }
            | Site::ProviderValue { value, .. }
            | Site::FieldValue { value, .. }
            | Site::Address { value }
            | Site::LoadPath { value }
            | Site::LoadSymbol { value, .. } => Some(&value.prefix),
            Site::TargetKey { prefix, .. }
            | Site::StateKey { prefix, .. }
            | Site::ArgKey { prefix, .. }
            | Site::PluginNamespace { prefix, .. }
            | Site::PluginMember { prefix, .. } => Some(prefix),
        }
    }

    /// Where the enclosing call's extent was guessed, for any call site.
    fn guessed(&self) -> Option<u32> {
        match self {
            Site::ArgKey { call, .. } => call.guessed,
            _ => self.call().and_then(|c| c.guessed),
        }
    }

    pub(crate) fn value(&self) -> Option<&Str> {
        match self {
            Site::DriverValue { value, .. }
            | Site::ProviderValue { value, .. }
            | Site::FieldValue { value, .. }
            | Site::Address { value }
            | Site::LoadPath { value }
            | Site::LoadSymbol { value, .. } => Some(value),
            _ => None,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let span = |r: &Range<usize>| json!([r.start, r.end]);
        let mut out = json!({
            "kind": self.kind(),
            "call": self.call().map(|c| c.callee.name()),
            "keyword": self.keyword(),
            "prefix": self.prefix(),
        });
        if let (Some(call), Some(map)) = (self.call(), out.as_object_mut()) {
            map.insert("present_keys".to_string(), json!(call.keys));
            map.insert("selected".to_string(), json!(call.selected));
        }
        if let (Site::ArgKey { call, .. }, Some(map)) = (self, out.as_object_mut()) {
            map.insert("call".to_string(), json!(call.callee));
            map.insert("present_keys".to_string(), json!(call.keys));
        }
        if let (Some(value), Some(map)) = (self.value(), out.as_object_mut()) {
            map.insert("quote".to_string(), json!(value.quote.name()));
            map.insert("edit".to_string(), span(&value.edit));
            map.insert("token".to_string(), span(&value.token));
        }
        let word = match self {
            Site::TargetKey { edit, .. }
            | Site::StateKey { edit, .. }
            | Site::ArgKey { edit, .. }
            | Site::PluginNamespace { edit, .. }
            | Site::PluginMember { edit, .. } => Some(edit),
            _ => None,
        };
        if let (Some(edit), Some(map)) = (word, out.as_object_mut()) {
            map.insert("edit".to_string(), span(edit));
            map.insert("token".to_string(), span(edit));
        }
        if let (Site::PluginMember { plugin, path, .. }, Some(map)) = (self, out.as_object_mut()) {
            map.insert("plugin".to_string(), json!(plugin));
            if !path.is_empty() {
                map.insert("path".to_string(), json!(path));
            }
        }
        out
    }
}

/// Why a heph answer is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// The file rebinds the callee (`def target(...)`), so heph's schema does
    /// not apply.
    CalleeRebound {
        name: String,
    },
    /// The cursor sits inside a lexer error's span; `span`, `line` and
    /// `message` name the root cause (the first error on that line).
    InLexError {
        kind: &'static str,
        span: Range<usize>,
        line: u32,
        message: String,
    },
    NotASite,
    /// The registry snapshot is still loading.
    ProvidersLoading,
    /// The document lies outside the repo the server is bound to.
    OutsideRoot,
}

impl Reason {
    fn to_json(&self) -> Value {
        match self {
            Reason::CalleeRebound { name } => json!({"reason": "callee_rebound", "name": name}),
            Reason::InLexError {
                kind,
                span,
                line,
                message,
            } => json!({
                "reason": "in_lex_error",
                "kind": kind,
                "span": [span.start, span.end],
                "line": line,
                "message": message,
            }),
            Reason::NotASite => json!({"reason": "not_a_site"}),
            Reason::ProvidersLoading => json!({"reason": "providers_loading"}),
            Reason::OutsideRoot => json!({"reason": "outside_root"}),
        }
    }
}

/// What a present answer could not do in full.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Degraded {
    /// The enclosing call is unclosed; its extent stopped at this line.
    CallExtentGuessed { line: u32 },
    /// The value is an unterminated string: the edit stops at the end of the
    /// run of characters valid for the site.
    EditToWordEnd,
    /// The name sets come from a parse this many versions behind.
    AstStale { behind: i32 },
    /// No version of the document has parsed: no name sets at all.
    AstAbsent,
    /// A lexer error lies before the cursor; it hides only the bytes of its
    /// span.
    LexErrorBefore { span: Range<usize> },
}

impl Degraded {
    fn to_json(&self) -> Value {
        match self {
            Degraded::CallExtentGuessed { line } => {
                json!({"degraded": "call_extent_guessed", "line": line})
            }
            Degraded::EditToWordEnd => json!({"degraded": "edit_to_word_end"}),
            Degraded::AstStale { behind } => json!({"degraded": "ast_stale", "behind": behind}),
            Degraded::AstAbsent => json!({"degraded": "ast_absent"}),
            Degraded::LexErrorBefore { span } => {
                json!({"degraded": "lex_error_before", "span": [span.start, span.end]})
            }
        }
    }
}

/// The call whose arguments the cursor is in, for signature help: the
/// innermost round bracket open at the cursor whose `(` follows a name path
/// (`f(`, `heph.node.app(`; not `def f(`, not `x().f(`, not a grouping or
/// tuple paren). It does not replace the site: the cursor in
/// `heph.node.app(name = "//a:│")` is an `address` site and also argument 0 of
/// `heph.node.app`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallArg {
    /// The callee's dotted path: `["heph", "node", "app"]`.
    pub callee: Vec<String>,
    /// The 0-based argument under the cursor: the commas written directly
    /// inside the call before it.
    pub index: usize,
    /// The argument's keyword, once its `name =` is written before the
    /// cursor.
    pub keyword: Option<String>,
}

impl CallArg {
    fn to_json(&self) -> Value {
        json!({
            "callee": self.callee.join("."),
            "index": self.index,
            "keyword": self.keyword,
        })
    }
}

/// The resolver's answer: the site, why it is empty when it is, and what a
/// present answer could not do in full.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolution {
    pub site: Site,
    pub reason: Option<Reason>,
    pub degraded: Vec<Degraded>,
    /// The call the cursor is an argument of, whatever the site.
    pub call_arg: Option<CallArg>,
}

impl Resolution {
    pub(crate) fn none(reason: Reason) -> Resolution {
        Resolution {
            site: Site::None,
            reason: Some(reason),
            degraded: Vec::new(),
            call_arg: None,
        }
    }

    /// `call_arg` is a field of the `site` object, present only when the
    /// cursor is in a call's arguments.
    pub(crate) fn to_json(&self) -> Value {
        let mut site = self.site.to_json();
        if let (Some(call_arg), Some(map)) = (&self.call_arg, site.as_object_mut()) {
            map.insert("call_arg".to_string(), call_arg.to_json());
        }
        json!({
            "site": site,
            "reason": self.reason.as_ref().map(Reason::to_json),
            "degraded": self.degraded.iter().map(Degraded::to_json).collect::<Vec<_>>(),
        })
    }
}

/// Everything the resolver reads about one document.
pub(crate) struct Doc<'a> {
    pub text: &'a str,
    pub tokens: &'a Tokens,
    pub overlay: Option<&'a Overlay>,
    pub ast: AstState,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Characters valid in a driver or provider name, for the end of an
/// unterminated string's edit.
fn is_name_byte(b: u8) -> bool {
    is_ident_byte(b) || b == b'-' || b == b'.'
}

/// Characters valid in an address or load path.
fn is_address_byte(b: u8) -> bool {
    is_name_byte(b) || matches!(b, b'/' | b':' | b'@' | b'+' | b'~')
}

impl Doc<'_> {
    fn toks(&self) -> &[Tok] {
        &self.tokens.toks
    }

    fn tok(&self, i: usize) -> Option<&Tok> {
        self.tokens.toks.get(i)
    }

    fn text_of(&self, t: &Tok) -> &str {
        self.text.get(t.range()).unwrap_or("")
    }

    /// Index of the first token starting at or after `o`.
    fn first_at_or_after(&self, o: usize) -> usize {
        self.toks().partition_point(|t| (t.start as usize) < o)
    }

    /// The last significant (non-comment) token ending at or before `o`,
    /// at an index above `floor`.
    fn prev_significant(&self, o: usize, floor: Option<usize>) -> Option<usize> {
        let mut i = self.toks().partition_point(|t| (t.end as usize) <= o);
        while i > 0 {
            i -= 1;
            if floor.is_some_and(|f| i <= f) {
                return None;
            }
            if self.tok(i).is_some_and(|t| t.kind != Kind::Comment) {
                return Some(i);
            }
        }
        None
    }

    /// Whether `pos` lies strictly inside a string-like token that started
    /// before it: a closed string or an unterminated one.
    fn inside_string(&self, pos: usize) -> bool {
        let i = self.toks().partition_point(|t| (t.start as usize) < pos);
        i > 0
            && self.tok(i - 1).is_some_and(|t| {
                matches!(
                    t.kind,
                    Kind::Str | Kind::Error(ErrorKind::UnterminatedString { .. })
                ) && (t.end as usize) > pos
            })
    }

    /// The indent (bytes of leading blanks) of the line containing `at`.
    fn indent_of(&self, at: usize) -> usize {
        let ls = line_start(self.text, at);
        self.text.get(ls..).map_or(0, |rest| {
            rest.len() - rest.trim_start_matches([' ', '\t']).len()
        })
    }

    fn line_of(&self, at: usize) -> u32 {
        self.text
            .get(..at.min(self.text.len()))
            .map_or(0, |b| b.matches('\n').count() as u32)
    }

    /// Where the guessed extent of the unclosed opener at `open` ends: the
    /// start of the first later line that ends it, or past EOF.
    fn guessed_extent(&self, open: usize) -> usize {
        let indent = self.indent_of(open);
        let mut ls = line_end(self.text, open) + 1;
        while ls < self.text.len() {
            let le = line_end(self.text, ls);
            let line = self.text.get(ls..le).unwrap_or("");
            if let Some(i) = line.find(|c: char| c != ' ' && c != '\t' && c != '\r') {
                let first = line.as_bytes().get(i).copied().unwrap_or(b' ');
                let skipped = first == b'#' || self.inside_string(ls) || self.inside_string(ls + i);
                if !skipped && i <= indent && !matches!(first, b')' | b']' | b'}') {
                    return ls;
                }
            }
            ls = le + 1;
        }
        // One past the end of the text, because a cursor at the end is still
        // inside the call.
        self.text.len() + 1
    }

    /// The end of opener `i`'s extent, and the guessed line when it was not
    /// closed by a matching closer.
    fn extent(&self, i: usize) -> (usize, Option<u32>) {
        let Some(t) = self.tok(i) else {
            return (self.text.len(), None);
        };
        if t.link == NO_LINK {
            let end = self.guessed_extent(t.start as usize);
            return (end, Some(self.line_of(end)));
        }
        let closer = self
            .tok(t.link as usize)
            .map_or(self.text.len(), |c| c.start as usize);
        if t.popped {
            (closer, Some(self.line_of(closer)))
        } else {
            (closer, None)
        }
    }

    /// The openers still open at `o`, outermost first.
    fn open_stack(&self, o: usize) -> Vec<usize> {
        let mut stack: Vec<usize> = Vec::new();
        let upto = self.first_at_or_after(o);
        for i in 0..upto {
            let Some(t) = self.tok(i) else { continue };
            match t.kind {
                Kind::Open(_) => stack.push(i),
                Kind::Close(_) if t.link != NO_LINK => {
                    // Pop the openers this closer ended (its match and any
                    // mismatched ones above it).
                    while let Some(&top) = stack.last() {
                        if self.tok(top).is_some_and(|x| x.link as usize == i) {
                            stack.pop();
                        } else {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        // An unclosed opener whose guessed extent ends before the cursor is
        // not open at the cursor.
        stack.retain(|&i| {
            self.tok(i)
                .is_none_or(|t| t.link != NO_LINK || self.guessed_extent(t.start as usize) > o)
        });
        stack
    }

    /// The builtin callee of the round opener at `i`, with its span.
    fn callee_of(&self, i: usize) -> Option<(Builtin, Range<usize>)> {
        let t = self.tok(i)?;
        if t.kind != Kind::Open(Bracket::Round) || i == 0 {
            return None;
        }
        let c = self.tok(i - 1)?;
        if i >= 2 && self.tok(i - 2).is_some_and(|d| d.kind == Kind::Dot) {
            return None;
        }
        let builtin = match c.kind {
            Kind::Load => Builtin::Load,
            Kind::Ident => Builtin::of(self.text_of(c))?,
            _ => return None,
        };
        Some((builtin, c.range()))
    }

    /// The dotted name path before the round opener at `i` (`f(` is `["f"]`,
    /// `heph.node.app(` is `["heph", "node", "app"]`). `None` for any other
    /// bracket, a `def`'s parameter list, a path whose receiver is an
    /// expression (`x().f(`, `"s".format(`), and a paren with no name before
    /// it.
    fn callee_path(&self, i: usize) -> Option<Vec<String>> {
        if self.tok(i)?.kind != Kind::Open(Bracket::Round) {
            return None;
        }
        let mut first = i.checked_sub(1)?;
        if self.tok(first)?.kind != Kind::Ident {
            return None;
        }
        while let Some(dot) = first.checked_sub(1)
            && self.tok(dot).is_some_and(|t| t.kind == Kind::Dot)
        {
            // A receiver that is not a name: `x().f(`, `"s".format(`.
            let name = dot.checked_sub(1)?;
            if self.tok(name)?.kind != Kind::Ident {
                return None;
            }
            first = name;
        }
        if first
            .checked_sub(1)
            .and_then(|j| self.tok(j))
            .is_some_and(|t| t.kind == Kind::Keyword && self.text_of(t) == "def")
        {
            return None;
        }
        Some(
            (first..i)
                .step_by(2)
                .filter_map(|j| self.tok(j))
                .map(|t| self.text_of(t).to_string())
                .collect(),
        )
    }

    /// The closed-string content of token `t` (between its quotes).
    fn string_content(&self, t: &Tok) -> Option<Range<usize>> {
        let text = self.text_of(t);
        let body_at = text.find(['"', '\''])?;
        let quote = text.as_bytes().get(body_at).copied()?;
        let triple = text
            .get(body_at..)
            .is_some_and(|b| b.starts_with(&(quote as char).to_string().repeat(3)));
        let q = if triple { 3 } else { 1 };
        let start = t.start as usize + body_at + q;
        let end = (t.end as usize).checked_sub(q)?;
        (start <= end).then_some(start..end)
    }

    /// The call whose `(` is token `i`.
    fn call_at(&self, i: usize, cursor: Option<usize>) -> Option<Call> {
        let (callee, callee_span) = self.callee_of(i)?;
        let open = self.tok(i)?.start as usize;
        let (end, guessed) = self.extent(i);
        let selector = match callee {
            Builtin::Target => "driver",
            Builtin::ProviderState => "provider",
            Builtin::Load => "",
        };
        let (keys, selected) = self.keys_in(i, end, cursor, selector);
        Some(Call {
            callee,
            callee_span,
            open,
            end,
            guessed,
            keys,
            selected,
        })
    }

    /// The call to a plain-named non-builtin function whose `(` is token `i`.
    fn arg_call_at(&self, i: usize, cursor: Option<usize>) -> Option<ArgCall> {
        let t = self.tok(i)?;
        if t.kind != Kind::Open(Bracket::Round) {
            return None;
        }
        let c = self.tok(i.checked_sub(1)?)?;
        if c.kind != Kind::Ident || Builtin::of(self.text_of(c)).is_some() {
            return None;
        }
        // Not a member call (`x.f(`), and not a `def`'s parameter list.
        if let Some(before) = i.checked_sub(2).and_then(|j| self.tok(j))
            && (before.kind == Kind::Dot
                || (before.kind == Kind::Keyword && self.text_of(before) == "def"))
        {
            return None;
        }
        let (end, guessed) = self.extent(i);
        let (keys, _) = self.keys_in(i, end, cursor, "");
        Some(ArgCall {
            callee: self.text_of(c).to_string(),
            guessed,
            keys,
        })
    }

    /// The keyword names written directly inside the call whose `(` is token
    /// `i` (up to `end`), the one under `cursor` excluded; and the string
    /// value of the `selector` keyword, if any.
    fn keys_in(
        &self,
        i: usize,
        end: usize,
        cursor: Option<usize>,
        selector: &str,
    ) -> (Vec<String>, Option<String>) {
        let mut keys = Vec::new();
        let mut selected = None;
        let mut depth = 0usize;
        let mut j = i + 1;
        while let Some(t) = self.tok(j) {
            if t.start as usize >= end {
                break;
            }
            match t.kind {
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth = depth.saturating_sub(1),
                Kind::Ident if depth == 0 => {
                    let next = self.tok(j + 1);
                    if next.is_some_and(|n| n.kind == Kind::Equal) {
                        let name = self.text_of(t);
                        let under =
                            cursor.is_some_and(|o| t.start as usize <= o && o <= t.end as usize);
                        if !under && !keys.iter().any(|k| k == name) {
                            keys.push(name.to_string());
                        }
                        if name == selector
                            && let Some(v) = self.tok(j + 2)
                            && v.kind == Kind::Str
                        {
                            selected = self
                                .string_content(v)
                                .and_then(|r| self.text.get(r))
                                .map(str::to_string);
                        }
                    }
                }
                _ => {}
            }
            j += 1;
        }
        (keys, selected)
    }

    /// The identifier-like token under the cursor (the cursor anywhere in it,
    /// or right after it).
    fn word_at(&self, o: usize) -> Option<usize> {
        let i = self.toks().partition_point(|t| (t.end as usize) < o);
        let t = self.tok(i)?;
        let word = matches!(t.kind, Kind::Ident | Kind::Load | Kind::Keyword);
        (word && t.start as usize <= o && o <= t.end as usize).then_some(i)
    }

    /// The token whose span contains the cursor by its kind's boundary rule.
    fn inside(&self, o: usize) -> Option<usize> {
        let i = self.toks().partition_point(|t| (t.start as usize) < o);
        // Only a token starting before the cursor can contain it.
        (0..i)
            .rev()
            .take(2)
            .find(|&j| self.tok(j).is_some_and(|t| t.contains(o)))
    }

    /// A string value at token `i`, closed or unterminated.
    fn str_at(&self, i: usize, o: usize, valid: fn(u8) -> bool) -> Option<Str> {
        let t = self.tok(i)?;
        match t.kind {
            Kind::Str => {
                let content = self.string_content(t)?;
                let prefix = self
                    .text
                    .get(content.start..o.max(content.start))?
                    .to_string();
                Some(Str {
                    edit: content.clone(),
                    token: t.range(),
                    content: self.text.get(content.clone())?.to_string(),
                    prefix,
                    quote: Quote::Closed,
                })
            }
            Kind::Error(ErrorKind::UnterminatedString { triple: false }) => {
                let text = self.text_of(t);
                let quote_at = text.find(['"', '\''])?;
                let content_start = t.start as usize + quote_at + 1;
                let bytes = self.text.as_bytes();
                let mut run_end = content_start;
                while run_end < t.end as usize && bytes.get(run_end).copied().is_some_and(valid) {
                    run_end += 1;
                }
                let prefix_end = o.clamp(content_start, t.end as usize);
                Some(Str {
                    edit: t.start as usize..run_end.max(o.min(t.end as usize)).min(t.end as usize),
                    token: t.range(),
                    content: self.text.get(content_start..run_end)?.to_string(),
                    prefix: self.text.get(content_start..prefix_end)?.to_string(),
                    quote: Quote::Open,
                })
            }
            _ => None,
        }
    }

    /// The root cause of the lexer error at token `i`: the first error on its
    /// line.
    fn lex_error_reason(&self, i: usize) -> Reason {
        let t = self.tok(i).copied();
        let line_start_at = t.map_or(0, |t| line_start(self.text, t.start as usize));
        let root = self
            .tokens
            .errors
            .iter()
            .filter_map(|e| self.tok(e.token as usize).map(|t| (e, t)))
            .find(|(_, t)| line_start(self.text, t.start as usize) == line_start_at)
            .map(|(e, t)| (e.message.clone(), *t))
            .or_else(|| t.map(|t| (self.tokens.error_message(i).unwrap_or("").to_string(), t)));
        match root {
            Some((message, t)) => Reason::InLexError {
                kind: match t.kind {
                    Kind::Error(ErrorKind::UnterminatedString { .. }) => "unterminated_string",
                    _ => "other",
                },
                span: t.range(),
                line: self.line_of(t.start as usize),
                message,
            },
            None => Reason::NotASite,
        }
    }

    /// The nearest lexer error ending at or before `o` that does not contain it.
    fn error_before(&self, o: usize) -> Option<Range<usize>> {
        let upto = self.first_at_or_after(o);
        self.toks()
            .get(..upto)?
            .iter()
            .rev()
            .find(|t| matches!(t.kind, Kind::Error(_)) && !t.contains(o) && (t.end as usize) <= o)
            .map(Tok::range)
    }
}

/// Classify byte offset `o` of `doc`. `None` positions (past the end) are
/// handled by the caller.
pub(crate) fn resolve(doc: &Doc<'_>, o: usize) -> Resolution {
    let stack = doc.open_stack(o);
    let mut resolution = resolve_site(doc, o, &stack);
    resolution.call_arg = call_arg(doc, o, &stack);
    resolution
}

/// The site at `o`, given the openers still open there.
fn resolve_site(doc: &Doc<'_>, o: usize, stack: &[usize]) -> Resolution {
    let site = classify(doc, o, stack);
    let mut resolution = match site {
        Ok(site) => Resolution {
            site,
            reason: None,
            degraded: Vec::new(),
            call_arg: None,
        },
        Err(reason) => return Resolution::none(reason),
    };
    // Shadowing is decided here for every feature. Every site inside a
    // `target(` / `provider_state(` call is shadowed with its callee.
    // `Site::call` gives those sites: a second list here could miss a new
    // kind.
    let callee = match &resolution.site {
        Site::PluginNamespace { .. } | Site::PluginMember { .. } => Some("heph"),
        site => site.call().map(|call| call.callee.name()),
    };
    let ast_degraded = match doc.ast {
        AstState::Current => None,
        AstState::Stale { behind } => Some(Degraded::AstStale { behind }),
        AstState::Absent => Some(Degraded::AstAbsent),
    };
    if let Some(name) = callee
        && is_rebound(doc.overlay, name)
    {
        // The rebinding came from the overlay, so its staleness is part of the
        // answer even though the answer is empty.
        return Resolution {
            site: Site::None,
            reason: Some(Reason::CalleeRebound {
                name: name.to_string(),
            }),
            degraded: ast_degraded.into_iter().collect(),
            call_arg: None,
        };
    }
    if let Some(line) = resolution.site.guessed() {
        resolution
            .degraded
            .push(Degraded::CallExtentGuessed { line });
    }
    if resolution
        .site
        .value()
        .is_some_and(|v| v.quote == Quote::Open)
    {
        resolution.degraded.push(Degraded::EditToWordEnd);
    }
    resolution.degraded.extend(ast_degraded);
    if let Some(span) = doc.error_before(o) {
        resolution.degraded.push(Degraded::LexErrorBefore { span });
    }
    resolution
}

/// The call whose arguments `o` lies in (see [`CallArg`]), from the openers
/// still open there. Only tokens before the cursor count: an argument's
/// keyword is known once its `=` is written, and an error after the cursor
/// changes nothing. `None` in a comment, outside any call, and when the
/// file rebinds the callee path's first name.
fn call_arg(doc: &Doc<'_>, o: usize, stack: &[usize]) -> Option<CallArg> {
    if doc
        .inside(o)
        .and_then(|i| doc.tok(i))
        .is_some_and(|t| t.kind == Kind::Comment)
    {
        return None;
    }
    // The innermost call wins; a list, dict or grouping paren between it and
    // the cursor does not hide it.
    let (open, callee) = stack
        .iter()
        .rev()
        .find_map(|&i| doc.callee_path(i).map(|path| (i, path)))?;
    if callee
        .first()
        .is_some_and(|root| is_rebound(doc.overlay, root))
    {
        return None;
    }
    let upto = doc.first_at_or_after(o);
    let mut index = 0;
    let mut arg_start = open + 1;
    let mut i = open + 1;
    while i < upto {
        let Some(t) = doc.tok(i) else { break };
        match t.kind {
            // Still open at the cursor: everything after it is inside it.
            Kind::Open(_) if stack.contains(&i) => break,
            // Closed (or popped) before the cursor: skip its contents.
            Kind::Open(_) if t.link != NO_LINK && t.link as usize > i => {
                i = t.link as usize;
            }
            // Unclosed, its guessed extent ended before the cursor.
            Kind::Open(_) => {
                let end = doc.guessed_extent(t.start as usize);
                i = doc.first_at_or_after(end).max(i + 1);
                continue;
            }
            Kind::Comma => {
                index += 1;
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let significant =
        |from: usize| (from..upto).find(|&j| doc.tok(j).is_some_and(|t| t.kind != Kind::Comment));
    let keyword = significant(arg_start).and_then(|name| {
        let t = doc.tok(name).filter(|t| t.kind == Kind::Ident)?;
        let eq = significant(name + 1)?;
        (doc.tok(eq)?.kind == Kind::Equal).then(|| doc.text_of(t).to_string())
    });
    Some(CallArg {
        callee,
        index,
        keyword,
    })
}

fn classify(doc: &Doc<'_>, o: usize, stack: &[usize]) -> Result<Site, Reason> {
    let inside = doc.inside(o);
    let inside_tok = inside.and_then(|i| doc.tok(i)).copied();

    // A comment is never a site.
    if inside_tok.is_some_and(|t| t.kind == Kind::Comment) {
        return Err(Reason::NotASite);
    }

    let innermost = stack.last().copied();
    let enclosing_call = innermost.and_then(|i| doc.call_at(i, Some(o)).map(|c| (i, c)));

    // A string at the cursor: closed, or unterminated (not a triple quote).
    if let Some(i) = inside
        && let Some(t) = inside_tok
        && matches!(
            t.kind,
            Kind::Str | Kind::Error(ErrorKind::UnterminatedString { triple: false })
        )
    {
        return string_site(doc, i, o, enclosing_call).ok_or_else(|| {
            if matches!(t.kind, Kind::Error(_)) {
                doc.lex_error_reason(i)
            } else {
                Reason::NotASite
            }
        });
    }
    // Any other lexer error at the cursor.
    if let Some(i) = inside
        && inside_tok.is_some_and(|t| matches!(t.kind, Kind::Error(_)))
    {
        return Err(doc.lex_error_reason(i));
    }
    if inside_tok.is_some_and(|t| t.kind == Kind::Str) {
        return Err(Reason::NotASite);
    }

    let word = doc.word_at(o);
    let word_tok = word.and_then(|i| doc.tok(i)).copied();
    let word_start = word_tok.map_or(o, |t| t.start as usize);
    let edit = word_tok.map_or(o..o, |t| t.range());
    let prefix = doc.text.get(word_start..o).unwrap_or("").to_string();

    // The callee identifier of a builtin call.
    if let (Some(i), Some(t)) = (word, word_tok)
        && t.kind == Kind::Ident
        && Builtin::of(doc.text_of(&t)).is_some()
        && doc
            .tok(i + 1)
            .is_some_and(|n| n.kind == Kind::Open(Bracket::Round))
        && let Some(call) = doc.call_at(i + 1, None)
    {
        return Ok(Site::Callee { call });
    }

    // `heph.` and `heph.<plugin>.` member paths.
    if let Some(site) = dotted_site(doc, word, o, &edit, &prefix) {
        return Ok(site);
    }

    let Some((open_idx, call)) = enclosing_call else {
        return innermost
            .and_then(|i| arg_key_site(doc, i, o, word_tok, word_start, edit, prefix))
            .ok_or(Reason::NotASite);
    };
    if call.callee == Builtin::Load {
        return Err(Reason::NotASite);
    }
    let prev = doc.prev_significant(word_start, Some(open_idx));
    let prev_tok = prev.and_then(|i| doc.tok(i)).copied();
    match prev_tok.map(|t| t.kind) {
        // Right after `(` or `,`: a key.
        None | Some(Kind::Comma) => Ok(key_site(call, edit, prefix)),
        Some(Kind::Equal) => {
            // A value position with no string yet: only `driver =` and
            // `provider =` are sites.
            let keyword = prev
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| doc.tok(i))
                .filter(|k| k.kind == Kind::Ident)
                .map(|k| doc.text_of(k).to_string());
            let value = Str {
                edit: edit.clone(),
                token: edit,
                content: prefix.clone(),
                prefix,
                quote: Quote::Absent,
            };
            match (call.callee, keyword.as_deref()) {
                (Builtin::Target, Some("driver")) => Ok(Site::DriverValue { call, value }),
                (Builtin::ProviderState, Some("provider")) => {
                    Ok(Site::ProviderValue { call, value })
                }
                // Another field's value is a site only once it is a string
                // (`string_site`). Before that, a variable or an expression
                // can start here, and the stock analysis completes those.
                _ => Err(Reason::NotASite),
            }
        }
        // After a complete argument with no comma: still a key; the bracket
        // stack needs no commas.
        Some(Kind::Str | Kind::Ident | Kind::Number | Kind::Close(_) | Kind::Error(_))
            if word_tok.is_none_or(|t| t.kind == Kind::Ident) =>
        {
            Ok(key_site(call, edit, prefix))
        }
        _ => Err(Reason::NotASite),
    }
}

/// A keyword-name position (right after the `(` or a `,`, on an identifier or
/// nothing) directly inside a call to a plain-named non-builtin function whose
/// `(` is token `open_idx`.
fn arg_key_site(
    doc: &Doc<'_>,
    open_idx: usize,
    o: usize,
    word_tok: Option<Tok>,
    word_start: usize,
    edit: Range<usize>,
    prefix: String,
) -> Option<Site> {
    if word_tok.is_some_and(|t| t.kind != Kind::Ident) {
        return None;
    }
    let prev = doc.prev_significant(word_start, Some(open_idx));
    if !matches!(
        prev.and_then(|i| doc.tok(i)).map(|t| t.kind),
        None | Some(Kind::Comma)
    ) {
        return None;
    }
    let call = doc.arg_call_at(open_idx, Some(o))?;
    Some(Site::ArgKey { call, edit, prefix })
}

fn key_site(call: Call, edit: Range<usize>, prefix: String) -> Site {
    match call.callee {
        Builtin::ProviderState => Site::StateKey { call, edit, prefix },
        _ => Site::TargetKey { call, edit, prefix },
    }
}

fn dotted_site(
    doc: &Doc<'_>,
    word: Option<usize>,
    o: usize,
    edit: &Range<usize>,
    prefix: &str,
) -> Option<Site> {
    // The token before the member being typed (or the cursor) must be a `.`.
    let member_start = word
        .and_then(|i| doc.tok(i))
        .map_or(o, |t| t.start as usize);
    let dot = doc.prev_significant(member_start, None)?;
    let dot_tok = doc.tok(dot)?;
    if dot_tok.kind != Kind::Dot || dot_tok.end as usize != member_start {
        return None;
    }
    // Walk left over `ident .` pairs.
    let mut segments: Vec<&str> = Vec::new();
    let mut i = dot;
    loop {
        let name = i.checked_sub(1).and_then(|j| doc.tok(j))?;
        if name.kind != Kind::Ident {
            return None;
        }
        segments.push(doc.text_of(name));
        let before = i.checked_sub(2).and_then(|j| doc.tok(j));
        match before {
            Some(b) if b.kind == Kind::Dot && b.end == name.start => i -= 2,
            _ => break,
        }
    }
    segments.reverse();
    match segments.as_slice() {
        ["heph"] => Some(Site::PluginNamespace {
            edit: edit.clone(),
            prefix: prefix.to_string(),
        }),
        // A driver's `Kwargs` nests one namespace per segment of its name.
        ["heph", plugin, path @ ..] if path.is_empty() || *plugin == "types" => {
            Some(Site::PluginMember {
                plugin: (*plugin).to_string(),
                path: path.iter().map(|s| (*s).to_string()).collect(),
                edit: edit.clone(),
                prefix: prefix.to_string(),
            })
        }
        _ => None,
    }
}

fn string_site(
    doc: &Doc<'_>,
    i: usize,
    o: usize,
    enclosing: Option<(usize, Call)>,
) -> Option<Site> {
    let t = *doc.tok(i)?;
    let prev = doc.prev_significant(t.start as usize, None);
    let prev_tok = prev.and_then(|p| doc.tok(p)).copied();
    let keyword = match prev_tok {
        Some(p) if p.kind == Kind::Equal => prev
            .and_then(|p| p.checked_sub(1))
            .and_then(|k| doc.tok(k))
            .filter(|k| k.kind == Kind::Ident)
            .map(|k| doc.text_of(k).to_string()),
        _ => None,
    };
    if let Some((open_idx, call)) = enclosing {
        // Directly inside the call (the innermost bracket is its `(`).
        let direct = prev.is_some_and(|p| p > open_idx);
        match (call.callee, keyword.as_deref()) {
            (Builtin::Target, Some("driver")) if direct => {
                let value = doc.str_at(i, o, is_name_byte)?;
                return Some(Site::DriverValue { call, value });
            }
            (Builtin::ProviderState, Some("provider")) if direct => {
                let value = doc.str_at(i, o, is_name_byte)?;
                return Some(Site::ProviderValue { call, value });
            }
            // Any other keyword's string value, unless it is an address
            // (`deps = "//x"`), which keeps its own site below.
            (Builtin::Target | Builtin::ProviderState, Some(key))
                if direct && !is_address_shaped(&doc.str_at(i, o, is_address_byte)?) =>
            {
                let value = doc.str_at(i, o, is_name_byte)?;
                return Some(Site::FieldValue {
                    key: key.to_string(),
                    call,
                    value,
                });
            }
            (Builtin::Load, _) => {
                let value = doc.str_at(i, o, is_address_byte)?;
                if prev == Some(open_idx) {
                    return Some(Site::LoadPath { value });
                }
                let path = doc
                    .tok(open_idx + 1)
                    .filter(|p| p.kind == Kind::Str)
                    .and_then(|p| doc.string_content(p))
                    .and_then(|r| doc.text.get(r))?
                    .to_string();
                return Some(Site::LoadSymbol { path, value });
            }
            _ => {}
        }
    }
    let value = doc.str_at(i, o, is_address_byte)?;
    is_address_shaped(&value).then_some(Site::Address { value })
}

/// Whether a string's text before the cursor starts an address.
fn is_address_shaped(value: &Str) -> bool {
    value.prefix.starts_with("//") || value.prefix.starts_with(':')
}

/// The selected driver (`target`) or provider (`provider_state`) of the call
/// whose `(` is the first bracket at or after byte `from`, the callee's end.
/// Completion, hover and diagnostics all read `driver = "…"` through this
/// function.
pub(crate) fn selected_after(doc: &Doc<'_>, from: usize) -> Option<String> {
    let i = doc.first_at_or_after(from);
    let t = doc.tok(i)?;
    if t.kind != Kind::Open(Bracket::Round) {
        return None;
    }
    doc.call_at(i, None)?.selected
}

/// The cheap address check of the `:` trigger: whether the cursor is inside a
/// string literal whose text before the cursor has the shape of an address.
/// That is a leading `:`, `//pkg:`, or a package path followed by `:`.
pub(crate) fn colon_is_address(doc: &Doc<'_>, o: usize) -> bool {
    let Some(i) = doc.inside(o) else {
        return false;
    };
    let Some(value) = doc.str_at(i, o, is_address_byte) else {
        return false;
    };
    let p = value.prefix.as_str();
    if p.starts_with(':') || p.starts_with("//") {
        return p.contains(':');
    }
    // A package path followed by `:`: `pkg/sub:`.
    p.split_once(':').is_some_and(|(pkg, _)| {
        !pkg.is_empty() && pkg.bytes().all(|b| is_name_byte(b) || b == b'/')
    })
}

/// The `/` trigger fires on a site only inside a string.
pub(crate) fn slash_in_string(doc: &Doc<'_>, o: usize) -> bool {
    doc.inside(o).and_then(|i| doc.tok(i)).is_some_and(|t| {
        matches!(
            t.kind,
            Kind::Str | Kind::Error(ErrorKind::UnterminatedString { .. })
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::lex::lex;
    use super::super::position::{self, Encoding};
    use super::*;
    use lsp_types::Position;

    /// Resolve the `│` in `fixture`.
    fn at(fixture: &str) -> Resolution {
        let (text, o) = split(fixture);
        let tokens = lex(&text);
        resolve(
            &Doc {
                text: &text,
                tokens: &tokens,
                overlay: None,
                ast: AstState::Current,
            },
            o,
        )
    }

    fn split(fixture: &str) -> (String, usize) {
        let o = fixture.find('│').expect("cursor marker");
        (fixture.replacen('│', "", 1), o)
    }

    fn with_overlay(fixture: &str, rebound: &[&str]) -> Resolution {
        let (text, o) = split(fixture);
        let tokens = lex(&text);
        let overlay = Overlay {
            rebound: rebound.iter().map(|s| s.to_string()).collect(),
            loaded: HashMap::new(),
        };
        resolve(
            &Doc {
                text: &text,
                tokens: &tokens,
                overlay: Some(&overlay),
                ast: AstState::Current,
            },
            o,
        )
    }

    /// Resolve an LSP position (line, UTF-16 column) the way the server does.
    fn at_position(text: &str, line: u32, character: u32) -> Option<Resolution> {
        let o = position::to_offset(text, Position::new(line, character), Encoding::Utf16)?;
        let tokens = lex(text);
        Some(resolve(
            &Doc {
                text,
                tokens: &tokens,
                overlay: None,
                ast: AstState::Current,
            },
            o,
        ))
    }

    fn kind(r: &Resolution) -> &'static str {
        r.site.kind()
    }

    #[test]
    fn site_position_past_the_end_of_the_line_or_document() {
        let text = "target(dri\nx = 1\n";
        assert!(at_position(text, 0, 11).is_none(), "past the line end");
        assert!(at_position(text, 9, 0).is_none(), "past the last line");
        let r = at_position(text, 0, 10).expect("end of line is a position");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_plugin_member_path_only_under_types() {
        let member = |fixture: &str| match at(fixture).site {
            Site::PluginMember {
                plugin,
                path,
                prefix,
                ..
            } => Some((plugin, path, prefix)),
            _ => None,
        };
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(
            member("x = heph.types.│\n"),
            Some(("types".to_string(), s(&[]), String::new()))
        );
        assert_eq!(
            member("def f(**kw: heph.types.oci.image.Kw│):\n"),
            Some(("types".to_string(), s(&["oci", "image"]), "Kw".to_string()))
        );
        assert_eq!(
            member("x = heph.types.bash.Kwa│rgs\n"),
            Some(("types".to_string(), s(&["bash"]), "Kwa".to_string())),
            "on the member, the prefix runs to the cursor"
        );
        assert_eq!(
            member("x = heph.fs.│\n"),
            Some(("fs".to_string(), s(&[]), String::new()))
        );
        assert_eq!(
            member("x = heph.fs.join.│\n"),
            None,
            "a plugin function has no members"
        );
    }

    #[test]
    fn site_non_ascii_before_the_cursor() {
        let text = "target(name = \"café\", dri)\n";
        // `dri` ends at UTF-16 column 25 (the `é` is one unit, two bytes).
        let r = at_position(text, 0, 25).expect("in range");
        assert_eq!(kind(&r), "target_key");
        assert_eq!(r.site.prefix(), Some("dri"));
    }

    #[test]
    fn site_comment_or_non_address_string() {
        assert_eq!(kind(&at("target(name = \"x\") # dri│\n")), "none");
        // A field's string value is a site. The handlers decide whether heph
        // has an answer there: only a field with string literals has one.
        assert_eq!(kind(&at("target(name = \"hel│lo\")\n")), "field_value");
        assert_eq!(kind(&at("other(name = \"hel│lo\")\n")), "none");
        assert_eq!(at("x = \"plain│\"\n").reason, Some(Reason::NotASite));
    }

    #[test]
    fn site_single_quoted_driver_value() {
        let single = at("target(name = 'x', driver = 'ex│')\n");
        let double = at("target(name = \"x\", driver = \"ex│\")\n");
        assert_eq!(kind(&single), "driver_value");
        assert_eq!(single.site.prefix(), double.site.prefix());
        assert_eq!(single.site.keyword(), Some("driver"));
    }

    /// `call_arg` over near misses: each fixture's callee path, argument
    /// index and keyword, or `None` where no call's arguments hold the cursor.
    #[test]
    fn call_arg_table() {
        /// The callee path, the argument index and the keyword.
        type Want = Option<(&'static str, usize, Option<&'static str>)>;
        let cases: &[(&str, Want)] = &[
            ("heph.node.app(│", Some(("heph.node.app", 0, None))),
            ("heph.node.app(│)", Some(("heph.node.app", 0, None))),
            ("heph.node.app()│", None),
            ("heph.node.a│pp()", None),
            ("heph.node.app(\"a\", │", Some(("heph.node.app", 1, None))),
            (
                "heph.node.app(\"a\", port = │",
                Some(("heph.node.app", 1, Some("port"))),
            ),
            (
                "heph.node.app(port = 1, na│",
                Some(("heph.node.app", 1, None)),
            ),
            (
                "heph.node.app(name = \"//a:│\")",
                Some(("heph.node.app", 0, Some("name"))),
            ),
            // Commas inside nested brackets and strings are not this call's.
            (
                "f([1, 2], {\"a\": (3, 4)}, \"x, y\", │",
                Some(("f", 3, None)),
            ),
            // The cursor inside a list or a grouping paren: the call around it.
            ("f(a, [1, 2, │", Some(("f", 1, None))),
            ("f(a, (1, │", Some(("f", 1, None))),
            // The inner call wins.
            (
                "heph.node.app(name = heph.fs.join(\"a\", │",
                Some(("heph.fs.join", 1, None)),
            ),
            (
                "heph.node.app(name = heph.fs.join(\"a\"), │",
                Some(("heph.node.app", 1, None)),
            ),
            // A keyword is known once its `=` is written before the cursor.
            ("f(port│ = 1)", Some(("f", 0, None))),
            ("f(port =│", Some(("f", 0, Some("port")))),
            ("f(# c\n  port = │", Some(("f", 0, Some("port")))),
            // Not a call: a `def`'s parameters, an expression receiver, a
            // bare paren, a comment.
            ("def f(a, │", None),
            ("x().f(│", None),
            ("\"s\".format(│", None),
            ("(1, │", None),
            ("f(a, # c│\n", None),
            // An unclosed call ends at the next column-0 line.
            ("f(a, b\nx = │", None),
            ("f(a,\n    b, │", Some(("f", 2, None))),
            // An error after the cursor changes nothing.
            ("f(a, │ \"unterminated\n", Some(("f", 1, None))),
            // Non-ASCII before the cursor.
            ("f(\"é\", │", Some(("f", 1, None))),
        ];
        for (fixture, want) in cases {
            let got = at(fixture)
                .call_arg
                .map(|c| (c.callee.join("."), c.index, c.keyword));
            let want = want.map(|(c, i, k)| (c.to_string(), i, k.map(str::to_string)));
            assert_eq!(got, want, "{fixture:?}");
        }
    }

    #[test]
    fn call_arg_off_when_the_root_name_is_rebound() {
        assert_eq!(with_overlay("heph.fs.join(│", &["heph"]).call_arg, None);
        assert!(with_overlay("heph.fs.join(│", &["join"]).call_arg.is_some());
    }

    #[test]
    fn site_nested_calls() {
        let r = at("target(name = f(x, dri│\n");
        assert_eq!(
            kind(&r),
            "arg_key",
            "the inner call is the site, not target"
        );
        match r.site {
            Site::ArgKey { call, prefix, .. } => {
                assert_eq!(call.callee, "f");
                assert_eq!(prefix, "dri");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn site_arg_key_in_any_plain_call() {
        let r = at("my_rule(name = \"a\", out = 1, sr│\n\nbroken = (\n");
        let Site::ArgKey { call, edit, prefix } = r.site else {
            panic!("{:?}", r.site);
        };
        assert_eq!(call.callee, "my_rule");
        assert_eq!(call.keys, vec!["name".to_string(), "out".to_string()]);
        assert_eq!((edit.end - edit.start, prefix.as_str()), (2, "sr"));
        assert!(
            r.degraded
                .iter()
                .any(|d| matches!(d, Degraded::CallExtentGuessed { .. })),
            "{:?}",
            r.degraded
        );
        assert_eq!(kind(&at("f(│)\n")), "arg_key", "right after the `(`");
        assert_eq!(kind(&at("f(x, │)\n")), "arg_key", "after a comma");
        assert_eq!(kind(&at("f(\n    a = 1,\n    │\n)\n")), "arg_key");
    }

    #[test]
    fn site_arg_key_is_not_every_bracket() {
        for fixture in [
            "def f(a, │):\n    pass\n", // the def's own parameters
            "x.f(│)\n",                 // a member call
            "f(a = │)\n",               // a value position
            "f(a = M│)\n",              // a value position, mid-word
            "f(**│)\n",                 // after `**`
            "f(x + │)\n",               // inside an expression
            "f([a, │])\n",              // inside a list argument
            "x = (a, │)\n",             // a tuple
        ] {
            assert_eq!(kind(&at(fixture)), "none", "{fixture:?}");
        }
        // A lex error after the cursor does not matter.
        assert_eq!(kind(&at("f(\"a\", │\n\"\"\"\n")), "arg_key");
        // heph's builtins keep their own sites.
        assert_eq!(kind(&at("target(│)\n")), "target_key");
        assert_eq!(kind(&at("provider_state(│)\n")), "state_key");
        assert_eq!(kind(&at("load(\"//x\", │)\n")), "none");
    }

    #[test]
    fn site_value_position() {
        assert_eq!(kind(&at("target(name = \"x\", cmd = M│)\n")), "none");
    }

    #[test]
    fn site_key_already_present_twice() {
        let r = at("target(name = \"a\", name = \"b\", │)\n");
        let call = r.site.call().expect("a call");
        assert_eq!(call.keys, vec!["name".to_string()], "excluded once");
    }

    #[test]
    fn site_triple_quoted_string_then_cursor() {
        let r = at("x = \"\"\"doc\n(not a call\n\"\"\"\ntarget(dri│\n");
        assert_eq!(kind(&r), "target_key", "the bracket stack is unaffected");
    }

    #[test]
    fn site_target_rebound_by_def_and_by_assignment() {
        // The overlay carries the names; either binding disables the schema.
        // Every site inside the call is shadowed, a field value included.
        for src in ["def target(**kw):\n    pass\n", "target = None\n"] {
            for call in [
                "target(dri│)\n",
                "target(name = \"x\", workdir = \"tr│\")\n",
            ] {
                let r = with_overlay(&format!("{src}{call}"), &["target"]);
                assert_eq!(kind(&r), "none", "{call}");
                assert_eq!(
                    r.reason,
                    Some(Reason::CalleeRebound {
                        name: "target".to_string()
                    }),
                    "{call}"
                );
            }
        }
    }

    #[test]
    fn site_empty_document() {
        let r = at("│");
        assert_eq!(kind(&r), "none");
    }

    #[test]
    fn site_inside_a_surrogate_pair() {
        let text = "x = \"😀\"\ntarget(dri)\n";
        // Column 6 is between the two halves of the emoji: no panic, and the
        // position lands on the emoji (inside the string).
        let r = at_position(text, 0, 6).expect("in range");
        assert_eq!(kind(&r), "none");
        let r = at_position(text, 1, 10).expect("in range");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_crlf() {
        let text = "x = 1\r\ntarget(name = \"x\", dri)\r\n";
        let r = at_position(text, 1, 22).expect("in range");
        assert_eq!(kind(&r), "target_key");
        assert_eq!(r.site.prefix(), Some("dri"));
    }

    #[test]
    fn site_lone_cr() {
        // A lone `\r` ends a line for the editor; the lexer treats it as
        // whitespace. The column still lands on the right byte.
        let text = "x = 1\rtarget(name = \"x\", dri)\n";
        let r = at_position(text, 1, 22).expect("in range");
        assert_eq!(kind(&r), "target_key");
        assert_eq!(r.site.prefix(), Some("dri"));
    }

    #[test]
    fn site_bom() {
        let text = "\u{feff}target(dri)\n";
        let r = at_position(text, 0, 11).expect("in range");
        assert_eq!(kind(&r), "target_key");
        assert_eq!(r.site.prefix(), Some("dri"));
    }

    #[test]
    fn site_tabs() {
        let r = at("target(\n\tname = \"x\",\n\tdri│\n)\n");
        assert_eq!(kind(&r), "target_key");
        assert_eq!(r.site.prefix(), Some("dri"));
    }

    #[test]
    fn site_load_with_alias() {
        let r = at("load(\"x\", a = \"b│\")\n");
        assert_eq!(kind(&r), "load_symbol");
        let r = at("load(\"//pk│\", \"b\")\n");
        assert_eq!(kind(&r), "load_path");
    }

    #[test]
    fn site_kwargs_and_args_splats() {
        assert_eq!(kind(&at("target(**kw│)\n")), "none");
        assert_eq!(kind(&at("target(*a, │)\n")), "target_key");
        assert_eq!(kind(&at("target(**kw, dri│)\n")), "target_key");
    }

    #[test]
    fn site_escaped_quote() {
        let r = at("target(name = \"a\\\"b\", dri│)\n");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_target_in_a_comment_and_in_strings() {
        assert_eq!(kind(&at("# target(\nx = dri│\n")), "none");
        assert_eq!(kind(&at("x = \"target(\"\ny = dri│\n")), "none");
        assert_eq!(kind(&at("x = 'target('\ny = dri│\n")), "none");
    }

    #[test]
    fn site_fstring() {
        let r = at("target(name = f\"x{y}\", dri│)\n");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_line_continuation() {
        let r = at("x = 1 + \\\n    2\ntarget(dri│)\n");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_mismatched_brackets() {
        assert_eq!(kind(&at("foo(]\ntarget(dri│\n")), "target_key");
        assert_eq!(kind(&at("x = [1, 2)\ntarget(dri│\n")), "target_key");
        let r = at("deps = [ target(│ ]\n");
        assert_eq!(kind(&r), "target_key");
    }

    #[test]
    fn site_reserved_words_and_literal_errors() {
        for fixture in [
            "with│",
            "from│",
            "import│",
            "01│",
            "\u{feff}│",
            "target(01│",
        ] {
            let r = at(fixture);
            assert!(
                matches!(kind(&r), "none" | "target_key"),
                "{fixture:?}: {r:?}"
            );
        }
        assert_eq!(kind(&at("with│")), "none");
    }

    #[test]
    fn site_resolver_on_10k_lines() {
        // Not asserted here: the 50 ms bound is `resolver_on_10k_lines_under_50ms`.
        let mut text = String::new();
        for i in 0..10_000 {
            text.push_str(&format!(
                "target(name = \"t{i}\", driver = \"exec\", cmd = \"x\")\n"
            ));
        }
        text.push_str("target(dri");
        let tokens = lex(&text);
        let o = text.len();
        let r = resolve(
            &Doc {
                text: &text,
                tokens: &tokens,
                overlay: None,
                ast: AstState::Current,
            },
            o,
        );
        assert_eq!(kind(&r), "target_key");
    }
}

#[cfg(test)]
mod cost {
    use super::super::lex::lex;
    use super::*;
    use std::time::{Duration, Instant};

    /// Three corpora of 10,000 lines: a clean one, one where every line is an
    /// unclosed call, and an adversarial one where every line is tab-indented,
    /// an unterminated string or a stray `$`.
    fn corpora() -> [(&'static str, String); 3] {
        let mut clean = String::new();
        let mut adversarial = String::new();
        // Every line an unclosed call: the bracket stack prunes each by its
        // guessed extent, which must stay linear.
        let mut unclosed = String::new();
        for _ in 0..10_000 {
            unclosed.push_str("x = foo(1,\n");
        }
        unclosed.push_str("target(name = \"last\", dri");
        for i in 0..10_000 {
            clean.push_str(&format!(
                "target(name = \"t{i}\", driver = \"exec\", cmd = \"echo {i}\")\n"
            ));
            adversarial.push_str(match i % 3 {
                0 => "\ttarget(name = \"x\")\n",
                1 => "x = \"unterminated\n",
                _ => "y = $ + 1\n",
            });
        }
        clean.push_str("target(name = \"last\", dri");
        adversarial.push_str("target(name = \"last\", dri");
        [
            ("clean", clean),
            ("adversarial", adversarial),
            ("unclosed", unclosed),
        ]
    }

    /// The fastest resolution over a few runs, the cursor at the end (the
    /// resolver walks every token before it).
    ///
    /// The fastest, not the slowest: a regression slows every run, while a
    /// preempted thread on a loaded CI runner slows only some. The slowest
    /// would measure the runner: a 6ms resolution can read as 95ms on a loaded
    /// macOS runner.
    fn time_resolve(text: &str) -> (Duration, Resolution) {
        let tokens = lex(text);
        let doc = Doc {
            text,
            tokens: &tokens,
            overlay: None,
            ast: AstState::Current,
        };
        let mut best = Duration::MAX;
        let mut last = None;
        for _ in 0..5 {
            let started = Instant::now();
            let r = resolve(&doc, text.len());
            best = best.min(started.elapsed());
            last = Some(r);
        }
        (best, last.unwrap())
    }

    /// The bound is about ten times the figure that `resolver_bench` measures, so a
    /// regression fails the test and noise does not.
    #[test]
    fn resolver_on_10k_lines_under_50ms() {
        for (name, text) in corpora() {
            let (took, r) = time_resolve(&text);
            assert_eq!(r.site.kind(), "target_key", "{name}");
            assert!(
                took < Duration::from_millis(50),
                "{name}: resolving took {took:?}"
            );
        }
    }

    /// The real figures: lexing (once per edit) and resolving (once per
    /// request) on each corpus. `cargo test --release -p plugin-buildfile
    /// resolver_bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a test"]
    fn resolver_bench() {
        for (name, text) in corpora() {
            let started = Instant::now();
            let tokens = lex(&text);
            let lexed = started.elapsed();
            let (resolved, _) = time_resolve(&text);
            println!(
                "{name}: {} bytes, {} tokens; lex {lexed:?}, resolve {resolved:?}",
                text.len(),
                tokens.toks.len()
            );
        }
    }
}
