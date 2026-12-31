//! The `buildfile.starlark` host. At instantiate it parses the modules of a
//! Starlark plugin, without evaluating them, and finds the exports and their
//! signatures. [`host`] makes it a host in the way a third party would. The
//! files come through [`PluginFiles`]: the files of a guest when heph runs it,
//! and made-up files in a test.
//!
//! The `buildfile` plugin can also recognize its own functions among all the
//! functions of an engine ([`plugins`], [`function_source`]). The editor uses
//! this to find a module's file, and `heph validate` to evaluate every plugin.
//!
//! The AST parsed here is the one evaluated later, so no file is read twice.

use super::run_file::is_exported;
use anyhow::Context;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use host_api::RequiresError;
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, PluginFn, PluginFnDef, RegisteredFn,
};
use hplugin::load_error::PluginFileError;
pub use hplugin_runtime::host::FileError;
use starlark::codemap::FileSpan;
use starlark::syntax::AstModule;
use starlark::syntax::ast::{
    AstExpr, AstLiteral, AstNoPayload, AstStmt, BinOp, DefP, Expr, ParameterP, Stmt,
};
use starlark_syntax::lexer::TokenInt;
use starlark_syntax::syntax::top_level_stmts::top_level_stmts;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The host's name within the `buildfile` plugin: `buildfile.starlark`.
pub const HOST_LOCAL: &str = "starlark";

/// The plugin surface this host provides. It only grows: a level-N host runs
/// every plugin of level ≤ N unchanged. A breaking change gets a new host name
/// instead.
pub const API_LEVEL: u64 = 1;

/// A plugin's files, by plugin path (`<asset>[/<relpath>]`, lexically
/// normalized). [`host`] implements it for a guest's files.
pub trait PluginFiles {
    fn read(&self, path: &str) -> Result<String, FileError>;

    /// Where the file `path` is on disk. Only for an editor to open (the LSP's
    /// go-to-definition): a path on disk is never in a message, a module name
    /// or a hash. `None` when the file is not on disk.
    fn locate(&self, _path: &str) -> Option<std::path::PathBuf> {
        None
    }
}

/// Accepts `requires` for `plugin` when it is an API level this host
/// provides. For a level that it does not provide, the error message is the
/// end of the engine's `plugin "x" 1.4.0 (manifest <src>) …`.
pub fn check_requires(plugin: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
    let host = format!("buildfile.{HOST_LOCAL}");
    let Some(level) = requires.as_u64().filter(|l| *l > 0) else {
        return Err(RequiresError::Misshapen(format!(
            "host.requires for {host} must be an API level, a positive integer like \
             {API_LEVEL}; got {requires}. A manifest made for a newer heph may use a form this \
             heph does not know; if so, upgrade heph"
        )));
    };
    if level > API_LEVEL {
        return Err(RequiresError::Unmet(format!(
            "requires {host} API level {level}; this heph provides {API_LEVEL}. Upgrade heph, \
             or use a release of {plugin:?} made for level {API_LEVEL}"
        )));
    }
    Ok(())
}

/// What `requires` this host takes, for the engine's list of hosts.
pub fn requires_summary() -> String {
    format!("API level {API_LEVEL}")
}

/// One parsed module of a plugin.
pub(crate) struct PluginModule {
    pub(crate) ast: AstModule,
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
    /// The entry's frozen module, once the plugin's modules have evaluated.
    /// The first call of one of its functions evaluates them, one evaluation at
    /// a time. A failure is not kept, so the next caller evaluates again.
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
    /// Parses `entry` and every module it loads, and finds its exports.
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
        let entry_module = modules
            .get(entry)
            .context("the entry module was not parsed")?;
        let exports = exports(&entry_module.ast);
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

    pub fn exports(&self) -> &[Export] {
        &self.exports
    }

    /// The plugin paths of every parsed module, sorted.
    pub fn module_paths(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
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

    /// The file on disk that `load(spec)` in module `current` reaches, for the
    /// editor alone. `//` is the plugin root, and `./` and `../` are relative
    /// to `current`, exactly as at parse ([`resolve_plugin_load`]). For a module
    /// that the parse reached, the answer is its recorded file. Any other (a
    /// load that the user is typing) is looked for in the directory of the
    /// asset that holds `current`, and must exist.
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
/// the calling evaluator. Another plugin that calls it through
/// `FunctionCaller` gets an error.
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
/// message names it: `@node/src/functions.star:12`, never a path on disk.
/// `None` for a function that is not from a Starlark plugin.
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
/// path. The editor uses it to tell a plugin module from a workspace file.
/// Module files are recorded with canonical paths. `file` is canonicalized only
/// when it does not match as given.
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
/// disk.
pub(crate) fn module_name(plugin: &str, path: &str) -> String {
    format!("@{plugin}/{path}")
}

/// The plugin that has the module `file`, the file name of a span
/// ([`module_name`]).
pub(crate) fn plugin_named<'r>(
    registry: &'r FunctionRegistry,
    file: &str,
) -> Option<&'r Arc<ScriptedPlugin>> {
    plugins(registry).find(|p| p.module_named(file).is_some())
}

/// Whether a span's file name is the name of a plugin module
/// ([`module_name`]). A workspace file is parsed under its absolute path, which
/// never starts with `@`.
pub(crate) fn is_module_name(file: &str) -> bool {
    file.starts_with('@') && !std::path::Path::new(file).is_absolute()
}

/// The 1-based line `at` starts on.
fn line_of(at: &FileSpan) -> usize {
    at.resolve_span().begin.line + 1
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

/// The `load()` that reaches a module.
struct Reached<'a> {
    /// The string as written, and where.
    spec: &'a str,
    at: FileSpan,
    /// The loading module's file on disk.
    file: Option<&'a std::path::Path>,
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
            return Err(self.refuse(by, message));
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
        for load in ast.loads() {
            let by = Reached {
                spec: load.module_id,
                at: load.span,
                file: file.as_deref(),
            };
            let target = resolve_plugin_load(path, by.spec)
                .map_err(|e| self.refuse(Some(&by), format!("load({:?}): {e:#}", by.spec)))?;
            self.visit(&target, Some(&by))?;
        }
        self.stack.pop();
        self.modules
            .insert(path.to_owned(), PluginModule { ast, file });
        Ok(())
    }

    /// `message` about the load `by`: `@node/src/functions.star:12: <message>`.
    /// The error also carries the place on disk, as a typed value and not in the
    /// text. For the entry, which no load reached, `message` alone.
    fn refuse(&self, by: Option<&Reached<'_>>, message: String) -> anyhow::Error {
        let Some(Reached { at, file, .. }) = by else {
            return anyhow::anyhow!(message);
        };
        let e = anyhow::anyhow!("{}:{}: {message}", at.filename(), line_of(at));
        match file {
            Some(file) => in_file(self.name, file, at, message).mark(e),
            None => e,
        }
    }

    fn read_error(&self, path: &str, by: Option<&Reached<'_>>, e: FileError) -> anyhow::Error {
        let at = match by {
            Some(by) => format!("load({:?})", by.spec),
            None => format!("entries.functions {path:?}"),
        };
        let message = match e {
            FileError::NotStartup { asset } => format!(
                "{at} reaches asset {asset:?}, which no entry of plugin {:?} on host \
                 buildfile.{HOST_LOCAL} names; a plugin module loads files of the assets that \
                 these entries name",
                self.name
            ),
            FileError::Missing => format!("{at}: plugin {:?} has no file {path}", self.name),
            FileError::Other(e) => format!("{at}: {e:#}"),
        };
        self.refuse(by, message)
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

/// The exports of the entry module: every public `def` directly at its top
/// level. When two have the same name, the last one, because that is the one
/// that an evaluation leaves.
fn exports(ast: &AstModule) -> Vec<Export> {
    let mut out = BTreeMap::new();
    for stmt in top_level_stmts(ast.statement()) {
        let Stmt::Def(d) = &stmt.node else { continue };
        let name = &d.name.node.ident;
        if is_exported(name) {
            let export = Export {
                name: name.clone(),
                line: line_of(&ast.file_span(d.name.span)),
                signature: signature_of(d),
                doc: docstring(&d.body).unwrap_or_default().to_owned(),
            };
            out.insert(name, export);
        }
    }
    out.into_values().collect()
}

/// A def's signature from its annotations, the reverse of `param_type_to_ty`.
/// Parameters before `*` are positional, and those after it are named. `*args`
/// is a variadic of `Any`. `**kwargs` has no counterpart and is left out, but
/// the Starlark call still takes it. A type that an annotation cannot express
/// is `Any`.
fn signature_of(d: &DefP<AstNoPayload>) -> FnSignature {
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
                    name: id.node.ident.clone().into(),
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
                sig.variadic = Some(Param::required(id.node.ident.clone(), ParamType::Any));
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
        Expr::Op(l, BinOp::BitOr, r) => match (param_type(l), param_type(r)) {
            (ParamType::Any, _) | (_, ParamType::Any) => ParamType::Any,
            (l, r) => ParamType::union(vec![l, r]),
        },
        _ => ParamType::Any,
    }
}

/// A default written as a literal. `Null` for a computed default, which the def
/// evaluates itself.
fn default_value(e: &AstExpr) -> Value {
    match &e.node {
        Expr::Literal(AstLiteral::String(s)) => Value::String(s.node.clone()),
        Expr::Literal(AstLiteral::Int(i)) => match &i.node {
            TokenInt::I32(n) => Value::Int(i64::from(*n)),
            TokenInt::BigInt(n) => i64::try_from(n)
                .map(Value::Int)
                .or_else(|_over_i64| u64::try_from(n).map(Value::Uint))
                .unwrap_or(Value::Null()),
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

pub(crate) mod evaluate;
pub(crate) mod host;
pub use evaluate::{CancelCheck, PluginEvalFailed, evaluate_plugins};

#[cfg(test)]
mod tests;
