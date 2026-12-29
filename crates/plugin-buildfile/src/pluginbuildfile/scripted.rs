//! The `buildfile.starlark` host: a Starlark plugin's modules parsed (never
//! evaluated) at instantiate, its exports and their signatures. [`host`]
//! implements `PluginHost` with it. The files come through [`PluginFiles`]: a
//! plugin's held tree when heph runs it, anything a test makes up otherwise.
//!
//! The AST parsed here is the one later evaluated (I11): exports and the
//! evaluated defs cannot disagree, and no file is read twice.

use anyhow::Context;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, PluginFn, PluginFnDef, RegisteredFn,
};
use hplugin::load_error::PluginFileError;
pub use hplugin_host::host::FileError;
use starlark::codemap::{FileSpan, Span};
use starlark::syntax::AstModule;
use starlark::syntax::ast::{
    AssignTarget, AstAssignTarget, AstExpr, AstLiteral, AstStmt, BinOp, DefP, Expr, ParameterP,
    Stmt,
};
use starlark_syntax::lexer::TokenInt;
use starlark_syntax::syntax::uniplate::Visit;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// The host's name within the `buildfile` plugin: `buildfile.starlark`.
pub const HOST_LOCAL: &str = "starlark";

/// The plugin surface this host provides. Monotone: a level-N host runs every
/// plugin of level ≤ N unchanged; a break gets a new host name instead.
pub const API_LEVEL: u64 = 1;

/// A plugin's files, by plugin path (`<asset>[/<relpath>]`, lexically
/// normalized). [`host`] implements it for a plugin's held tree.
pub trait PluginFiles {
    fn read(&self, path: &str) -> Result<String, FileError>;

    /// Where the file `path` is on disk, for an editor to open (the LSP's
    /// go-to-definition) and nothing else: a path on disk is never in a
    /// message, a module name or a hash (I7). `None` when it has none.
    fn locate(&self, _path: &str) -> Option<std::path::PathBuf> {
        None
    }
}

/// Accepts `requires` for `plugin` when it is an API level this host
/// provides. The message is the tail of the engine's
/// `plugin "x" 1.4.0 (manifest <src>) …`.
pub fn check_requires(plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
    let host = format!("buildfile.{HOST_LOCAL}");
    let Some(level) = requires.as_u64().filter(|l| *l > 0) else {
        anyhow::bail!(
            "requires an API level of {host}, a positive integer like {API_LEVEL}; got {}. A \
             manifest made for a newer heph may use a form this heph does not know; if so, \
             upgrade heph",
            describe_json(requires)
        );
    };
    if level > API_LEVEL {
        anyhow::bail!(
            "requires {host} API level {level}; this heph provides {API_LEVEL}. Upgrade heph, \
             or use a release of {plugin:?} made for level {API_LEVEL}"
        );
    }
    Ok(())
}

/// What `requires` this host takes, for the engine's list of hosts.
pub fn requires_summary() -> String {
    format!("API level {API_LEVEL}")
}

fn describe_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(b) => format!("the boolean {b}"),
        serde_json::Value::Number(n) => format!("the number {n}"),
        serde_json::Value::String(s) => format!("the string {s:?}"),
        serde_json::Value::Array(_) => "an array".to_owned(),
        serde_json::Value::Object(_) => "an object".to_owned(),
    }
}

/// One parsed module of a plugin.
pub(crate) struct PluginModule {
    pub(crate) ast: AstModule,
    /// Each `load()` of the module: the string as written and the plugin path
    /// it resolved to.
    pub(crate) loads: Vec<(String, String)>,
    /// The module's file on disk ([`PluginFiles::locate`]), for the editor
    /// only.
    pub(crate) file: Option<std::path::PathBuf>,
}

/// One exported function: a public top-level def of the entry file.
#[derive(Debug, Clone)]
pub struct Export {
    pub name: String,
    /// 1-based line of the `def`, in the entry file.
    pub line: usize,
    pub signature: FnSignature,
    pub doc: String,
}

/// A Starlark plugin as parsed at instantiate.
pub struct ScriptedPlugin {
    pub(crate) name: String,
    pub(crate) version: String,
    /// The `entries.functions` plugin path.
    pub(crate) entry: String,
    /// Every module the entry reaches, by plugin path.
    pub(crate) modules: BTreeMap<String, PluginModule>,
    pub(crate) exports: Vec<Export>,
    /// The entry's frozen module, once the plugin's modules have evaluated:
    /// at the first call of one of its functions, one evaluation at a time; a
    /// failure is not kept, so the next caller evaluates again.
    evaluated: once_cell::sync::OnceCell<starlark::environment::FrozenModule>,
    /// How many evaluations started, finished or not.
    evaluations: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for ScriptedPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedPlugin")
            .field("name", &self.name)
            .field("entry", &self.entry)
            .field("modules", &self.modules.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl ScriptedPlugin {
    /// Parses `entry` and every module it loads, checks the plugin's top-level
    /// rules that a parse can check, and finds its exports.
    pub fn parse(
        name: &str,
        version: &str,
        entry: &str,
        files: &dyn PluginFiles,
    ) -> anyhow::Result<Self> {
        let mut parser = Parser {
            name,
            files,
            modules: BTreeMap::new(),
            stack: Vec::new(),
        };
        parser.visit(entry, None)?;
        let modules = parser.modules;
        for (path, module) in &modules {
            check_top_level_calls(&Within::module(name, module))
                .with_context(|| format!("checking plugin module {path}"))?;
        }
        let entry_module = modules
            .get(entry)
            .context("the entry module was not parsed")?;
        let exports = exports(&Within::module(name, entry_module))?;
        Ok(Self {
            name: name.to_owned(),
            version: version.to_owned(),
            entry: entry.to_owned(),
            modules,
            exports,
            evaluated: once_cell::sync::OnceCell::new(),
            evaluations: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// The `entries.functions` plugin path.
    pub fn entry(&self) -> &str {
        &self.entry
    }

    pub fn exports(&self) -> &[Export] {
        &self.exports
    }

    /// The plugin paths of every parsed module, sorted.
    pub fn module_paths(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
    }

    /// The `load()`s of module `path`: each string as written and the plugin
    /// path it resolved to.
    pub fn module_loads(&self, path: &str) -> Option<&[(String, String)]> {
        self.modules.get(path).map(|m| m.loads.as_slice())
    }

    /// Module `path`'s file on disk, for the editor alone
    /// ([`PluginFiles::locate`]).
    pub fn module_file(&self, path: &str) -> Option<&std::path::Path> {
        self.modules.get(path)?.file.as_deref()
    }

    /// The plugin path of the module whose file on disk is `file`.
    pub fn module_at(&self, file: &std::path::Path) -> Option<&str> {
        self.modules
            .iter()
            .find(|(_, m)| m.file.as_deref() == Some(file))
            .map(|(path, _)| path.as_str())
    }

    /// The module whose spans name `file` ([`module_name`]).
    pub(crate) fn module_named(&self, file: &str) -> Option<&PluginModule> {
        self.modules
            .iter()
            .find(|(path, _)| module_name(&self.name, path) == file)
            .map(|(_, m)| m)
    }

    /// The file on disk `load(spec)` in module `current` reaches, for the
    /// editor alone: `//` is the plugin root, `./` and `../` are relative to
    /// `current`, exactly as at parse ([`resolve_plugin_load`]). A module
    /// the parse reached answers from its record; one it did not (a load
    /// being typed) is looked for in the same asset's directory as
    /// `current`, and must exist.
    pub fn load_file(&self, current: &str, spec: &str) -> Option<std::path::PathBuf> {
        let target = resolve_plugin_load(current, spec).ok()?;
        if let Some(file) = self.module_file(&target) {
            return Some(file.to_path_buf());
        }
        let (asset, rel) = current.split_once('/')?;
        let (target_asset, target_rel) = target.split_once('/')?;
        if asset != target_asset {
            return None;
        }
        let mut root = self.module_file(current)?;
        for _ in rel.split('/') {
            root = root.parent()?;
        }
        Some(root.join(target_rel)).filter(|f| f.is_file())
    }

    /// Where export `name` is defined: the entry's file on disk and the
    /// 1-based line of its `def`, for the editor alone.
    pub fn definition(&self, name: &str) -> Option<(&std::path::Path, usize)> {
        let line = self.exports.iter().find(|e| e.name == name)?.line;
        Some((self.module_file(&self.entry)?, line))
    }

    /// One [`PluginFnDef`] per export, each calling back into this plugin.
    pub fn function_defs(self: &Arc<Self>) -> Vec<PluginFnDef> {
        self.exports
            .iter()
            .map(|e| PluginFnDef {
                name: e.name.clone(),
                signature: e.signature.clone(),
                doc: e.doc.clone(),
                func: Arc::new(ScriptedFn {
                    plugin: Arc::clone(self),
                    name: e.name.clone(),
                }),
            })
            .collect()
    }
}

/// A Starlark plugin's exported def, as registered with the engine. BUILD
/// evaluation recognizes it (through [`PluginFn::as_any`]) and runs the def in
/// the calling evaluator; another plugin calling it through `FunctionCaller`
/// gets an error (D12).
pub(crate) struct ScriptedFn {
    pub(crate) plugin: Arc<ScriptedPlugin>,
    pub(crate) name: String,
}

#[async_trait::async_trait]
impl PluginFn for ScriptedFn {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        anyhow::bail!(
            "heph.{}.{}: starlark function; callable from BUILD files only",
            self.plugin.name,
            self.name
        )
    }

    fn as_any(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }
}

/// The Starlark plugin a registered function belongs to, when it is one.
pub(crate) fn plugin_of(rf: &RegisteredFn) -> Option<&Arc<ScriptedPlugin>> {
    rf.func
        .as_any()
        .and_then(|a| a.downcast_ref::<ScriptedFn>())
        .map(|f| &f.plugin)
}

/// Where the Starlark export `name` registered as `rf` is defined, as every
/// message names it: `@node/src/functions.star:12`, never a path on disk;
/// `None` for a function of any other plugin.
pub fn function_source(rf: &RegisteredFn, name: &str) -> Option<String> {
    let p = plugin_of(rf)?;
    let line = p.exports.iter().find(|e| e.name == name)?.line;
    Some(format!("{}:{line}", module_name(&p.name, &p.entry)))
}

/// Every Starlark plugin in `registry`, each once, in plugin-name order.
pub fn plugins(registry: &FunctionRegistry) -> impl Iterator<Item = &Arc<ScriptedPlugin>> {
    registry
        .plugins()
        .filter_map(|(_, fns)| fns.values().find_map(plugin_of))
}

/// The Starlark plugin module whose file on disk is `file`, with its plugin
/// path: how the editor tells a plugin module from a workspace file. Module
/// files are recorded canonical; `file` is canonicalized only when it does
/// not match as given.
pub fn module_at<'r>(
    registry: &'r FunctionRegistry,
    file: &std::path::Path,
) -> Option<(&'r Arc<ScriptedPlugin>, &'r str)> {
    plugins(registry).next()?;
    let find = |f: &std::path::Path| plugins(registry).find_map(|p| Some((p, p.module_at(f)?)));
    find(file).or_else(|| find(&std::fs::canonicalize(file).ok()?))
}

/// The name a module of plugin `plugin` is parsed under, which every span,
/// traceback and error names: `@node/src/functions.star`, never a path on
/// disk (I7).
pub(crate) fn module_name(plugin: &str, path: &str) -> String {
    format!("@{plugin}/{path}")
}

/// The plugin whose module a span's file name names ([`module_name`]).
pub(crate) fn plugin_named<'r>(
    registry: &'r FunctionRegistry,
    file: &str,
) -> Option<&'r Arc<ScriptedPlugin>> {
    plugins(registry).find(|p| p.module_named(file).is_some())
}

/// Whether a span's file name is a plugin module's ([`module_name`]): a
/// workspace file is parsed under its absolute path, which never starts
/// with `@`.
pub(crate) fn is_module_name(file: &str) -> bool {
    file.starts_with('@') && !std::path::Path::new(file).is_absolute()
}

/// `@node/src/functions.star:12`: where `span` of `ast` is.
fn site(ast: &AstModule, span: Span) -> String {
    let fs = ast.file_span(span);
    format!("{}:{}", fs.filename(), fs.resolve_span().begin.line + 1)
}

fn line_of(ast: &AstModule, span: Span) -> usize {
    ast.file_span(span).resolve_span().begin.line + 1
}

/// `message` about `at`, a span of the module of `plugin` whose file on disk
/// is `file`.
pub(crate) fn in_file(
    plugin: &str,
    file: &std::path::Path,
    at: &FileSpan,
    message: String,
) -> PluginFileError {
    let span = at.resolve_span();
    PluginFileError {
        plugin: plugin.to_owned(),
        file: file.to_path_buf(),
        begin: (span.begin.line, span.begin.column),
        end: (span.end.line, span.end.column),
        message,
    }
}

/// A module being checked, for an error in it to say where it is.
struct Within<'a> {
    plugin: &'a str,
    file: Option<&'a std::path::Path>,
    ast: &'a AstModule,
}

impl<'a> Within<'a> {
    fn module(plugin: &'a str, module: &'a PluginModule) -> Self {
        Self {
            plugin,
            file: module.file.as_deref(),
            ast: &module.ast,
        }
    }

    /// `message` about `span`: `@node/src/functions.star:12: <message>`, with
    /// the place on disk beside it, by type.
    fn refuse(&self, span: Span, message: String) -> anyhow::Error {
        let e = anyhow::anyhow!("{}: {message}", site(self.ast, span));
        match self.file {
            Some(file) => in_file(self.plugin, file, &self.ast.file_span(span), message).mark(e),
            None => e,
        }
    }
}

/// The `load()` that reaches a module.
struct Reached<'a> {
    from: &'a Within<'a>,
    /// The string as written, and where.
    spec: &'a str,
    span: Span,
}

struct Parser<'a> {
    name: &'a str,
    files: &'a dyn PluginFiles,
    modules: BTreeMap<String, PluginModule>,
    /// The modules being parsed, outermost first: a load back into one of
    /// them is a cycle.
    stack: Vec<String>,
}

impl Parser<'_> {
    /// Parses `path` and, depth first, everything it loads. `by` is the load
    /// that reached it; `None` for the entry.
    fn visit(&mut self, path: &str, by: Option<&Reached<'_>>) -> anyhow::Result<()> {
        if let Some(at) = self.stack.iter().position(|p| p == path) {
            let mut cycle: Vec<&str> = self.stack.iter().skip(at).map(String::as_str).collect();
            cycle.push(path);
            let message = format!(
                "load cycle in plugin {:?}: {}",
                self.name,
                cycle.join(" -> ")
            );
            return Err(match by {
                Some(by) => by.from.refuse(by.span, message),
                None => anyhow::anyhow!(message),
            });
        }
        if self.modules.contains_key(path) {
            return Ok(());
        }
        let text = self
            .files
            .read(path)
            .map_err(|e| self.read_error(path, by, e))?;
        // Canonical, so the editor's path for the document compares equal.
        let file = self
            .files
            .locate(path)
            .map(|f| std::fs::canonicalize(&f).unwrap_or(f));
        let ast = AstModule::parse(
            &module_name(self.name, path),
            text,
            &hxstarlark_fmt::DIALECT,
        )
        .map_err(|e| {
            let place = file
                .as_deref()
                .zip(e.span())
                .map(|(file, at)| in_file(self.name, file, at, e.without_diagnostic().to_string()));
            let e = e.into_anyhow();
            match place {
                Some(place) => place.mark(e),
                None => e,
            }
        })?;
        self.stack.push(path.to_owned());
        let mut loads = Vec::new();
        for stmt in top_level(&ast) {
            let Stmt::Load(load) = &stmt.node else {
                continue;
            };
            let spec = load.module.node.as_str();
            let span = load.module.span;
            let from = Within {
                plugin: self.name,
                file: file.as_deref(),
                ast: &ast,
            };
            let target = resolve_plugin_load(path, spec)
                .map_err(|e| from.refuse(span, format!("load({spec:?}): {e:#}")))?;
            let by = Reached {
                from: &from,
                spec,
                span,
            };
            self.visit(&target, Some(&by))?;
            loads.push((spec.to_owned(), target));
        }
        self.stack.pop();
        self.modules
            .insert(path.to_owned(), PluginModule { ast, loads, file });
        Ok(())
    }

    fn read_error(&self, path: &str, by: Option<&Reached<'_>>, e: FileError) -> anyhow::Error {
        let at = match by {
            Some(by) => format!("load({:?})", by.spec),
            None => format!("entries.functions {path:?}"),
        };
        let message = match e {
            FileError::NotStartup { asset } => format!(
                "{at} reaches asset {asset:?}, which plugin {:?} does not fetch at start-up; a \
                 plugin module loads files of start-up assets only",
                self.name
            ),
            FileError::Missing => format!("{at}: plugin {:?} has no file {path}", self.name),
            FileError::Other(e) => format!("{at}: {e:#}"),
        };
        match by {
            Some(by) => by.from.refuse(by.span, message),
            None => anyhow::anyhow!(message),
        }
    }
}

/// The plugin path a `load()` of `spec` in module `current` names: `//x` from
/// the plugin root, `./x` and `../x` from `current`'s directory, resolved
/// lexically and never above the root. Every other form (an absolute path,
/// `@other//x`, a bare name) is refused: a plugin reaches only its own tree.
pub(crate) fn resolve_plugin_load(current: &str, spec: &str) -> anyhow::Result<String> {
    let dir = current.rsplit_once('/').map_or("", |(dir, _)| dir);
    let joined = if let Some(rel) = spec.strip_prefix("//") {
        if rel.starts_with('/') {
            anyhow::bail!("a plugin load() path after `//` must not start with `/`");
        }
        hmodel::htpkg::join_rel_checked("", rel)
    } else if spec.starts_with("./") || spec.starts_with("../") {
        hmodel::htpkg::join_rel_checked(dir, spec)
    } else {
        anyhow::bail!(
            "a plugin load() path starts with `//` (the plugin's root), `./` or `../`; a plugin \
             loads only its own files"
        );
    }
    // The join's own message says "workspace root"; inside a plugin the
    // root is the plugin's.
    .map_err(|_escapes| anyhow::anyhow!("the path leaves the plugin's tree"))?;
    if joined.is_empty() || joined.ends_with('/') {
        anyhow::bail!("the path names a directory; a plugin loads files");
    }
    Ok(joined)
}

/// The module's top-level statements, `Statements` flattened.
fn top_level(ast: &AstModule) -> Vec<&AstStmt> {
    fn flatten<'a>(s: &'a AstStmt, out: &mut Vec<&'a AstStmt>) {
        match &s.node {
            Stmt::Statements(xs) => xs.iter().for_each(|x| flatten(x, out)),
            _ => out.push(s),
        }
    }
    let mut out = Vec::new();
    flatten(ast.statement(), &mut out);
    out
}

/// Visits every statement and expression a module runs at its top level: not
/// a def's body or a lambda's, but their defaults and annotations, which run
/// when the def does.
fn walk_top_level<'a>(ast: &'a AstModule, f: &mut impl FnMut(&'a AstExpr)) {
    fn expr<'a>(e: &'a AstExpr, f: &mut impl FnMut(&'a AstExpr)) {
        f(e);
        match &e.node {
            Expr::Lambda(l) => l.params.iter().for_each(|p| p.visit_expr(|c| expr(c, f))),
            _ => e.visit_expr(|c| expr(c, f)),
        }
    }
    fn def<'a>(d: &'a DefP<starlark::syntax::ast::AstNoPayload>, f: &mut impl FnMut(&'a AstExpr)) {
        d.params.iter().for_each(|p| p.visit_expr(|c| expr(c, f)));
        if let Some(ret) = &d.return_type {
            expr(&ret.expr, f);
        }
    }
    fn stmt<'a>(s: &'a AstStmt, f: &mut impl FnMut(&'a AstExpr)) {
        match &s.node {
            Stmt::Def(d) => def(d, f),
            _ => s.visit_children(|v| match v {
                Visit::Stmt(c) => stmt(c, f),
                Visit::Expr(e) => expr(e, f),
            }),
        }
    }
    stmt(ast.statement(), f);
}

/// Refuses a call, at a module's top level, of one of the plugin's own defs:
/// a def of this module or a name it loads (every load of a plugin module is
/// of another plugin module). A top level defines; it calls nothing of the
/// plugin (I9). Builtins that need a package fail when evaluated instead.
fn check_top_level_calls(module: &Within<'_>) -> anyhow::Result<()> {
    let ast = module.ast;
    let mut own: HashSet<&str> = HashSet::new();
    for s in top_level(ast) {
        collect_defs(s, &mut own);
        if let Stmt::Load(load) = &s.node {
            own.extend(load.args.iter().map(|a| a.local.node.ident.as_str()));
        }
    }
    let mut found = None;
    walk_top_level(ast, &mut |e| {
        if found.is_some() {
            return;
        }
        if let Expr::Call(callee, _) = &e.node
            && let Expr::Identifier(id) = &callee.node
            && own.contains(id.node.ident.as_str())
        {
            found = Some((id.node.ident.clone(), e.span));
        }
    });
    match found {
        Some((callee, span)) => Err(module.refuse(
            span,
            format!(
                "{callee:?} is a def of plugin {:?}; call this inside a def",
                module.plugin
            ),
        )),
        None => Ok(()),
    }
}

/// Every def bound at the module level: top-level ones and ones under a
/// top-level `if`/`for`, not ones inside another def.
fn collect_defs<'a>(s: &'a AstStmt, out: &mut HashSet<&'a str>) {
    match &s.node {
        Stmt::Def(d) => {
            out.insert(d.name.node.ident.as_str());
        }
        _ => s.visit_stmt(|c| collect_defs(c, out)),
    }
}

/// How a module-level name is bound.
enum Binding<'a> {
    /// A `def` directly at the top level.
    Def,
    /// A `def` under a top-level `if`/`for`: not an export.
    NestedDef,
    /// An assignment, an augmented assignment or a `for` variable; with the
    /// name it copies when its value is a bare name (`f = _impl`).
    Assign(Option<&'a str>),
    /// A `load()` argument.
    Load,
}

type Bound<'a> = (&'a str, Span, Binding<'a>);

/// Every module-level binding of `ast`, in source order.
fn module_bindings(ast: &AstModule) -> Vec<Bound<'_>> {
    fn target<'a>(t: &'a AstAssignTarget, alias: Option<&'a str>, out: &mut Vec<Bound<'a>>) {
        match &t.node {
            AssignTarget::Identifier(id) => {
                out.push((id.node.ident.as_str(), t.span, Binding::Assign(alias)));
            }
            AssignTarget::Tuple(xs) => xs.iter().for_each(|x| target(x, None, out)),
            AssignTarget::Index(_) | AssignTarget::Dot(..) => {}
        }
    }
    fn stmt<'a>(s: &'a AstStmt, direct: bool, out: &mut Vec<Bound<'a>>) {
        match &s.node {
            Stmt::Statements(xs) => xs.iter().for_each(|x| stmt(x, direct, out)),
            Stmt::Def(d) => out.push((
                d.name.node.ident.as_str(),
                d.name.span,
                if direct {
                    Binding::Def
                } else {
                    Binding::NestedDef
                },
            )),
            Stmt::Assign(a) => {
                let alias = match &a.rhs.node {
                    Expr::Identifier(id) => Some(id.node.ident.as_str()),
                    _ => None,
                };
                target(&a.lhs, alias, out);
            }
            Stmt::AssignModify(lhs, ..) => target(lhs, None, out),
            Stmt::Load(load) => out.extend(
                load.args
                    .iter()
                    .map(|a| (a.local.node.ident.as_str(), a.local.span, Binding::Load)),
            ),
            Stmt::For(f) => {
                target(&f.var, None, out);
                stmt(&f.body, false, out);
            }
            Stmt::If(_, body) => stmt(body, false, out),
            Stmt::IfElse(_, branches) => {
                stmt(&branches.0, false, out);
                stmt(&branches.1, false, out);
            }
            Stmt::Break | Stmt::Continue | Stmt::Pass | Stmt::Return(_) | Stmt::Expression(_) => {}
        }
    }
    let mut out = Vec::new();
    stmt(ast.statement(), true, &mut out);
    out
}

/// The exports of the entry module (D11): each public name bound by exactly
/// one top-level `def` and nothing else. A public name the parse cannot read
/// as one is refused, naming the line: bound twice, an alias of a function
/// (`app = _impl`) or loaded. A public value (`T = str`) is not exported.
fn exports(module: &Within<'_>) -> anyhow::Result<Vec<Export>> {
    let ast = module.ast;
    let bindings = module_bindings(ast);
    // The module's functions: what an alias copies.
    let functions: HashSet<&str> = bindings
        .iter()
        .filter(|(_, _, how)| matches!(how, Binding::Def | Binding::NestedDef | Binding::Load))
        .map(|(name, ..)| *name)
        .collect();
    let mut seen: BTreeMap<&str, Span> = BTreeMap::new();
    let mut defs: Vec<&str> = Vec::new();
    for (name, span, how) in &bindings {
        if !crate::pluginbuildfile::run_file::is_exported(name) {
            continue;
        }
        let private = format!("_{name}");
        match how {
            Binding::Load => {
                return Err(module.refuse(
                    *span,
                    format!(
                        "public name {name:?} is loaded; a plugin exports only its entry file's \
                         own defs. Load it under a private name ({private:?})"
                    ),
                ));
            }
            Binding::NestedDef if !seen.contains_key(name) => continue,
            _ => {}
        }
        if let Some(first) = seen.insert(name, *span) {
            return Err(module.refuse(
                *span,
                format!(
                    "public name {name:?} is bound twice (first at line {}); an exported \
                     function is bound by exactly one top-level def",
                    line_of(ast, first)
                ),
            ));
        }
        match how {
            Binding::Def => defs.push(name),
            Binding::Assign(Some(of)) if functions.contains(of) => {
                return Err(module.refuse(
                    *span,
                    format!(
                        "public name {name:?} is an alias of {of:?}; an exported function is a \
                         top-level def. Rename the def, or make the alias private ({private:?})"
                    ),
                ));
            }
            Binding::Assign(_) | Binding::NestedDef | Binding::Load => {}
        }
    }
    let reserved = crate::pluginbuildfile::run_file::builtin_global_names();
    let mut out = Vec::with_capacity(defs.len());
    for s in top_level(ast) {
        let Stmt::Def(d) = &s.node else { continue };
        let name = d.name.node.ident.as_str();
        if !defs.contains(&name) {
            continue;
        }
        if !name.is_ascii() {
            return Err(module.refuse(
                d.name.span,
                format!("exported function {name:?} is not an ASCII identifier"),
            ));
        }
        if reserved.contains(name) {
            return Err(module.refuse(
                d.name.span,
                format!("exported function {name:?} takes the name of a builtin; rename it"),
            ));
        }
        out.push(Export {
            name: name.to_owned(),
            line: line_of(ast, d.name.span),
            signature: signature_of(d),
            doc: docstring(&d.body).unwrap_or_default().to_owned(),
        });
    }
    Ok(out)
}

/// A def's signature from its annotations, the reverse of `param_type_to_ty`:
/// parameters before `*` are positional, after it named; `*args` is a
/// variadic of `Any`; `**kwargs` has no counterpart and is left out (the
/// Starlark call still takes it). What an annotation cannot say, `Any`.
fn signature_of(d: &DefP<starlark::syntax::ast::AstNoPayload>) -> FnSignature {
    let mut sig = FnSignature {
        positional: Vec::new(),
        named: Vec::new(),
        variadic: None,
        returns: d
            .return_type
            .as_ref()
            .map_or(ParamType::Any, |t| param_type(&t.expr)),
    };
    let mut after_star = false;
    for p in &d.params {
        match &p.node {
            ParameterP::Normal(id, ty, default) => {
                let param = Param {
                    name: intern(&id.node.ident),
                    ty: ty.as_ref().map_or(ParamType::Any, |t| param_type(&t.expr)),
                    default: default.as_ref().map(|d| default_value(d)),
                };
                if after_star {
                    sig.named.push(param);
                } else {
                    sig.positional.push(param);
                }
            }
            ParameterP::NoArgs => after_star = true,
            ParameterP::Args(id, _) => {
                after_star = true;
                sig.variadic = Some(Param::required(intern(&id.node.ident), ParamType::Any));
            }
            ParameterP::KwArgs(..) | ParameterP::Slash => {}
        }
    }
    sig
}

/// The [`ParamType`] an annotation names; `Any` for what has no counterpart
/// (`heph.types.*`, a callable, an alias through a variable).
fn param_type(e: &AstExpr) -> ParamType {
    fn ident(e: &AstExpr) -> Option<&str> {
        match &e.node {
            Expr::Identifier(id) => Some(id.node.ident.as_str()),
            _ => None,
        }
    }
    match &e.node {
        Expr::Identifier(id) => match id.node.ident.as_str() {
            "str" => ParamType::String,
            "bool" => ParamType::Bool,
            "int" => ParamType::Int,
            "float" => ParamType::Float,
            "None" => ParamType::Null,
            "list" => ParamType::List(Box::new(ParamType::Any)),
            "dict" => ParamType::Map(Box::new(ParamType::Any)),
            _ => ParamType::Any,
        },
        Expr::Index(b) if ident(&b.0) == Some("list") => {
            ParamType::List(Box::new(param_type(&b.1)))
        }
        Expr::Index2(b) if ident(&b.0) == Some("dict") && param_type(&b.1) == ParamType::String => {
            ParamType::Map(Box::new(param_type(&b.2)))
        }
        Expr::Op(l, BinOp::BitOr, r) => union(param_type(l), param_type(r)),
        _ => ParamType::Any,
    }
}

fn union(a: ParamType, b: ParamType) -> ParamType {
    if a == ParamType::Any || b == ParamType::Any {
        return ParamType::Any;
    }
    let mut members = Vec::new();
    for t in [a, b] {
        match t {
            ParamType::Union(ts) => members.extend(ts),
            t => members.push(t),
        }
    }
    let mut out: Vec<ParamType> = Vec::with_capacity(members.len());
    for t in members {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    ParamType::Union(out)
}

/// A default written as a literal; `None` (`Null`) for one that is computed,
/// which the def evaluates itself.
fn default_value(e: &AstExpr) -> Value {
    match &e.node {
        Expr::Literal(AstLiteral::String(s)) => Value::String(s.node.clone()),
        Expr::Literal(AstLiteral::Int(i)) => match &i.node {
            TokenInt::I32(n) => Value::Int(i64::from(*n)),
            TokenInt::BigInt(_) => Value::Null(),
        },
        Expr::Literal(AstLiteral::Float(f)) => Value::Float(f.node),
        Expr::Identifier(id) => match id.node.ident.as_str() {
            "True" => Value::Bool(true),
            "False" => Value::Bool(false),
            _ => Value::Null(),
        },
        Expr::List(xs) => Value::List(xs.iter().map(default_value).collect()),
        _ => Value::Null(),
    }
}

/// The def body's docstring: its first statement, when a string literal.
fn docstring(body: &AstStmt) -> Option<&str> {
    match &body.node {
        Stmt::Statements(xs) => xs.first().and_then(docstring),
        Stmt::Expression(e) => match &e.node {
            Expr::Literal(AstLiteral::String(s)) => Some(s.node.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// A parameter name for `'static` ([`Param::name`]), leaked once per distinct
/// name for the process: a `local` plugin re-instantiated by every LSP engine
/// rebuild reuses its names instead of leaking them again.
fn intern(name: &str) -> &'static str {
    static NAMES: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Default::default);
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(n) = names.get(name) {
        return n;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(leaked);
    leaked
}

pub(crate) mod evaluate;
pub(crate) mod host;
pub use evaluate::{CancelCheck, PluginEvalFailed, evaluate_plugins};

#[cfg(test)]
mod tests;
