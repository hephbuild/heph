//! What a vendor plugin's BUILD functions return: credential source and
//! presentation declarations, as the plain dicts the `auth` plugin parses.
//!
//! A first-party vendor plugin ships presenters and pure functions, and no
//! source of its own. A function such as `heph.<vendor>.profile` or
//! `heph.<vendor>.access_token` expands to an `exec` source over a tool the user
//! declares. The function holds the vendor's conventions: the argv, the field
//! map, a literal username, a ttl under the token's life. The expansion is the
//! dict `heph.auth.exec(...)` returns for the same arguments, so it parses, keys
//! and runs exactly as the hand-written source. Each vendor plugin pins its
//! dicts in a unit test, and the engine's golden test pins their resolution keys
//! against the hand-written calls.
//!
//! The builder lives in the SDK because a plugin may not reach into another
//! plugin's crate. The alternative is to call `heph.auth.exec` through a
//! [`FunctionCaller`](crate::function::FunctionCaller), which keeps `auth`'s code
//! the only writer of the dict. But that costs a cdylib a host round trip per
//! call, and the function needs the caller at construction. The dict is small,
//! and the tests above hold it equal to `auth`'s.

use crate::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use crate::htspec::FromSpecValue;
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use std::collections::HashMap;
use std::sync::Arc;

/// The key `heph.auth.literal(v)` returns its value under, and the one a
/// literal serializes under in the resolution key.
pub const LITERAL_KEY: &str = "literal";

/// The fields every source declaration accepts beside its own, copied from a
/// function's arguments as written.
pub const COMMON_KEYS: [&str; 4] = ["when", "credentials", "present", "hint"];

/// `heph.auth.literal(value)`: a fixed value in a field map.
pub fn literal(value: impl Into<String>) -> Value {
    Value::Map(HashMap::from([(
        LITERAL_KEY.to_string(),
        Value::String(value.into()),
    )]))
}

/// One string or a list of them, as `credentials` takes.
pub fn strs() -> ParamType {
    <Vec<String> as FromSpecValue>::spec_param_type()
}

/// The shape of a presentation, as a vendor function's `present` argument
/// and return type. It names the four keys. `helper` is the host's type
/// ([`helper_ty`](crate::credential::helper_ty)), which the engine defines
/// from every registered presenter's declared settings. So it crosses to the
/// host by name and is checked there as `auth`'s own `present` is. `netrc`
/// stays looser than `auth`'s own type.
pub fn presentation_ty() -> ParamType {
    presentation_ty_with(crate::credential::helper_ty())
}

/// [`presentation_ty`] with `helper` typed as `helper`: for a function
/// presenting through its own plugin's presenter. Its return type names that
/// presenter's dict ([`helper_dict_ty`](crate::credential::helper_dict_ty)), so
/// the function's unit test holds what it returns to what its presenter takes.
pub fn presentation_ty_with(helper: ParamType) -> ParamType {
    let setting = ParamType::union(vec![
        ParamType::String,
        ParamType::Bool,
        ParamType::Int,
        ParamType::list(ParamType::String),
    ]);
    ParamType::strukt(vec![
        ("env", ParamType::map(ParamType::String)),
        ("files", ParamType::map(ParamType::String)),
        ("helper", helper),
        ("netrc", ParamType::map(setting)),
    ])
}

/// The shape of what [`ExecSource::build`] returns.
pub fn exec_source_ty() -> ParamType {
    ParamType::strukt(vec![
        ("kind", ParamType::literal("exec")),
        ("run", ParamType::list(ParamType::String)),
        (
            "fields",
            ParamType::map(ParamType::union(vec![
                ParamType::String,
                ParamType::strukt(vec![(LITERAL_KEY, ParamType::String)]),
            ])),
        ),
        ("expires", ParamType::String),
        ("login", ParamType::list(ParamType::list(ParamType::String))),
        ("tools", ParamType::list(ParamType::String)),
        ("env", ParamType::map(ParamType::String)),
        ("pass_env", ParamType::list(ParamType::String)),
        ("yields", ParamType::String),
        ("ttl", ParamType::String),
        ("when", ParamType::String),
        ("credentials", strs()),
        ("present", presentation_ty()),
        ("hint", ParamType::String),
    ])
}

/// The optional parameters for [`COMMON_KEYS`], which every vendor source
/// function takes.
pub fn common_params() -> Vec<Param> {
    vec![
        Param::optional("when", ParamType::String, Value::Null()),
        Param::optional("credentials", strs(), Value::Null()),
        Param::optional("present", presentation_ty(), Value::Null()),
        Param::optional("hint", ParamType::String, Value::Null()),
    ]
}

/// An `exec` source declaration, built as `heph.auth.exec(...)` builds it.
#[derive(Debug, Clone)]
pub struct ExecSource {
    out: HashMap<String, Value>,
    fields: HashMap<String, Value>,
    login: Vec<Value>,
    tools: Vec<Value>,
}

impl ExecSource {
    /// A source running `run`; `run[0]` must name a file one of its tools
    /// provides.
    pub fn new<S: Into<String>>(run: impl IntoIterator<Item = S>) -> Self {
        Self {
            out: HashMap::from([
                ("kind".to_string(), Value::String("exec".to_string())),
                (
                    "run".to_string(),
                    Value::List(run.into_iter().map(|a| Value::String(a.into())).collect()),
                ),
            ]),
            fields: HashMap::new(),
            login: Vec::new(),
            tools: Vec::new(),
        }
    }

    /// Material field `field` read from the JSON key (or dotted path) `path`.
    pub fn field(mut self, field: &str, path: &str) -> Self {
        self.fields
            .insert(field.to_string(), Value::String(path.to_string()));
        self
    }

    /// Material field `field` fixed to `value`. The value is not secret: it is
    /// part of the resolution key.
    pub fn literal(mut self, field: &str, value: &str) -> Self {
        self.fields.insert(field.to_string(), literal(value));
        self
    }

    /// The JSON key carrying the material's expiry.
    pub fn expires(mut self, key: &str) -> Self {
        self.out
            .insert("expires".to_string(), Value::String(key.to_string()));
        self
    }

    /// One more login argv, run by `heph auth login`.
    pub fn login<S: Into<String>>(mut self, argv: impl IntoIterator<Item = S>) -> Self {
        self.login.push(Value::List(
            argv.into_iter().map(|a| Value::String(a.into())).collect(),
        ));
        self
    }

    /// More tool target addresses, in order.
    pub fn tools<S: Into<String>>(mut self, addrs: impl IntoIterator<Item = S>) -> Self {
        self.tools
            .extend(addrs.into_iter().map(|a| Value::String(a.into())));
        self
    }

    /// Variables for the command and its `login`, as `heph.auth.exec`'s `env`
    /// takes them. Nothing is written when `vars` is empty, so an empty `vars`
    /// gives the same declaration and key as no call to `env`.
    pub fn env(mut self, vars: impl IntoIterator<Item = (String, String)>) -> Self {
        let vars: HashMap<String, Value> = vars
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        if !vars.is_empty() {
            self.out.insert("env".to_string(), Value::Map(vars));
        }
        self
    }

    /// Host variables handed to the command by name, as `heph.auth.exec`'s
    /// `pass_env` takes them (checked with [`opt_pass_env`]). Nothing is
    /// written when `names` is empty, so an empty `names` gives the same
    /// declaration and key as no call to `pass_env`.
    pub fn pass_env(mut self, names: Vec<String>) -> Self {
        if !names.is_empty() {
            self.out.insert(
                "pass_env".to_string(),
                Value::List(names.into_iter().map(Value::String).collect()),
            );
        }
        self
    }

    /// The material kind the source yields, by its registered name. The host
    /// looks it up among the registered kinds when it checks the credential.
    pub fn kind(mut self, kind: &str) -> Self {
        self.out
            .insert("yields".to_string(), Value::String(kind.to_string()));
        self
    }

    /// The source `ttl`, bounding material that reports no expiry, when set.
    pub fn ttl(mut self, ttl: Option<String>) -> Self {
        if let Some(t) = ttl {
            self.out.insert("ttl".to_string(), Value::String(t));
        }
        self
    }

    /// Copy each of [`COMMON_KEYS`] the call set, as written.
    pub fn common(mut self, args: &FnArgs) -> Self {
        for k in COMMON_KEYS {
            if let Some(v) = args.named.get(k)
                && !matches!(v, Value::Null())
            {
                self.out.insert(k.to_string(), v.clone());
            }
        }
        self
    }

    /// The source's own presentation, unless the call passed one.
    pub fn present_unless_set(mut self, present: Value) -> Self {
        self.out.entry("present".to_string()).or_insert(present);
        self
    }

    /// The declaration.
    pub fn build(mut self) -> Value {
        if !self.fields.is_empty() {
            self.out
                .insert("fields".to_string(), Value::Map(self.fields));
        }
        if !self.login.is_empty() {
            self.out
                .insert("login".to_string(), Value::List(self.login));
        }
        if !self.tools.is_empty() {
            self.out
                .insert("tools".to_string(), Value::List(self.tools));
        }
        Value::Map(self.out)
    }
}

/// A string argument: `None` when absent or `None`, an error when empty or
/// not a string. `func` is the function's display name.
pub fn opt_string(args: &FnArgs, func: &str, name: &str) -> anyhow::Result<Option<String>> {
    match args.named.get(name) {
        None | Some(Value::Null()) => Ok(None),
        Some(Value::String(v)) if !v.is_empty() => Ok(Some(v.clone())),
        Some(Value::String(_)) => anyhow::bail!("{func}: `{name}` must not be empty"),
        Some(other) => anyhow::bail!("{func}: `{name}` must be a string, got {other:?}"),
    }
}

/// A string argument that must be set.
pub fn req_string(args: &FnArgs, func: &str, name: &str) -> anyhow::Result<String> {
    opt_string(args, func, name)?.ok_or_else(|| anyhow::anyhow!("{func}: `{name}` is required"))
}

/// The parameter type of a `login` argument, as `heph.auth.exec` takes it:
/// one argv, or a list of argvs (each may be a bare string).
pub fn login_ty() -> ParamType {
    ParamType::list(strs())
}

/// A `login` argument ([`login_ty`]) as argvs, read as `heph.auth.exec`'s
/// parser reads it: a list that holds only strings is one argv, otherwise each
/// item is one. `None` when absent; `Some(vec![])` for `[]`, which declares no
/// login. An empty argv inside a list is refused.
pub fn opt_argvs(
    args: &FnArgs,
    func: &str,
    name: &str,
) -> anyhow::Result<Option<Vec<Vec<String>>>> {
    use anyhow::Context as _;
    let items = match args.named.get(name) {
        None | Some(Value::Null()) => return Ok(None),
        Some(Value::List(items)) => items,
        Some(other) => {
            anyhow::bail!("{func}: `{name}` must be an argv or a list of argvs, got {other:?}")
        }
    };
    let argv =
        |v: &Value| Vec::<String>::from_spec_value(v).with_context(|| format!("{func}: `{name}`"));
    if items.iter().all(|i| matches!(i, Value::String(_))) {
        let one = argv(&Value::List(items.clone()))?;
        return Ok(Some(if one.is_empty() { vec![] } else { vec![one] }));
    }
    let argvs = items.iter().map(argv).collect::<anyhow::Result<Vec<_>>>()?;
    if argvs.iter().any(Vec::is_empty) {
        anyhow::bail!("{func}: `{name}` holds an empty argv");
    }
    Ok(Some(argvs))
}

/// A string-or-list argument ([`strs`]) as strings; empty when absent. An
/// empty string in it is refused.
pub fn opt_strings(args: &FnArgs, func: &str, name: &str) -> anyhow::Result<Vec<String>> {
    use anyhow::Context as _;
    let out = match args.named.get(name) {
        None | Some(Value::Null()) => return Ok(Vec::new()),
        Some(v) => {
            Vec::<String>::from_spec_value(v).with_context(|| format!("{func}: `{name}`"))?
        }
    };
    if out.iter().any(String::is_empty) {
        anyhow::bail!("{func}: `{name}` holds an empty string");
    }
    Ok(out)
}

/// A string-or-list argument ([`strs`]) that must be set and name at least
/// one string, as a vendor function's `tools` must.
pub fn req_strings(args: &FnArgs, func: &str, name: &str) -> anyhow::Result<Vec<String>> {
    if matches!(args.named.get(name), None | Some(Value::Null())) {
        anyhow::bail!("{func}: `{name}` is required");
    }
    let out = opt_strings(args, func, name)?;
    if out.is_empty() {
        anyhow::bail!("{func}: `{name}` must not be empty");
    }
    Ok(out)
}

/// A `{string: string}` argument; empty when absent.
pub fn opt_str_map(
    args: &FnArgs,
    func: &str,
    name: &str,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    use anyhow::Context as _;
    match args.named.get(name) {
        None | Some(Value::Null()) => Ok(std::collections::BTreeMap::new()),
        Some(v) => std::collections::BTreeMap::<String, String>::from_spec_value(v)
            .with_context(|| format!("{func}: `{name}`")),
    }
}

/// The `pass_env` parameter of a vendor function declaring an `exec`
/// source: one name or a list of them, `default` when not written. This is
/// the one place a function's default is stated: the signature fills it in
/// for an absent argument, and [`opt_pass_env`] reads what was filled. The
/// type admits no `None`, so `pass_env = None` is refused at the call
/// rather than read as "none" or "the default". A plugin's default holds the
/// variables that select which login or configuration its CLI reads. It never
/// holds a variable that carries a secret.
pub fn pass_env_param(default: &[&str]) -> Param {
    Param::optional(
        "pass_env",
        strs(),
        Value::List(
            default
                .iter()
                .map(|n| Value::String((*n).to_string()))
                .collect(),
        ),
    )
}

/// A `pass_env` argument ([`pass_env_param`]) as the names the source
/// passes, sorted. When it is not written, it is the signature's default. A
/// written list replaces the default, and `[]` passes none. Each name is
/// checked as `heph.auth.exec`'s parser checks it ([`validate_pass_env`]), so a
/// bad one is reported where it was written.
///
/// It keeps no default of its own: `args` must have been checked against a
/// signature declaring [`pass_env_param`], which always fills the argument
/// in. A missing (or `None`) value means the function's signature lacks that
/// parameter. That is an error, not an empty list.
pub fn opt_pass_env(args: &FnArgs, func: &str) -> anyhow::Result<Vec<String>> {
    use anyhow::Context as _;
    let names = match args.named.get("pass_env") {
        None | Some(Value::Null()) => anyhow::bail!(
            "{func}: internal error: `pass_env` was not filled from the signature \
             (the function must declare it with `pass_env_param`)"
        ),
        Some(v) => {
            Vec::<String>::from_spec_value(v).with_context(|| format!("{func}: `pass_env`"))?
        }
    };
    validate_pass_env(names).with_context(|| format!("{func}: `pass_env`"))
}

/// An `exec` source's `pass_env`, sorted: exact variable names, each once.
/// `PATH` is refused as it is in `env`: the command already gets the host's,
/// which is where the probe looked `run[0]` up. The `auth` plugin's parser and
/// every function declaring the field share this check.
pub fn validate_pass_env(mut names: Vec<String>) -> anyhow::Result<Vec<String>> {
    for name in &names {
        let mut bytes = name.bytes();
        let ok = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !ok {
            anyhow::bail!(
                "an `exec` source's `pass_env` names {name:?}, which is not a variable name \
                 ([A-Za-z_][A-Za-z0-9_]*): it passes exact names, not patterns"
            );
        }
        if name == "PATH" {
            anyhow::bail!(
                "an `exec` source may not pass `PATH` through: the command already gets the \
                 host's, which is where the probe looked `run[0]` up"
            );
        }
    }
    names.sort_unstable();
    if let Some([twice, _]) = names.windows(2).find(|w| w.first() == w.last()) {
        anyhow::bail!("an `exec` source's `pass_env` names `{twice}` twice");
    }
    Ok(names)
}

/// The first positional argument, one string or a list of them, which must
/// not be empty. `what` names it in an error (e.g. "`hosts`").
pub fn positional_strings(args: &FnArgs, func: &str, what: &str) -> anyhow::Result<Vec<String>> {
    use anyhow::Context as _;
    let Some(v) = args.positional.first() else {
        anyhow::bail!("{func}: {what} is required")
    };
    let out = Vec::<String>::from_spec_value(v).with_context(|| format!("credential {what}"))?;
    if out.is_empty() {
        anyhow::bail!("{func}: {what} must not be empty");
    }
    Ok(out)
}

/// The pure body of a vendor function. It takes the plugin's name (as
/// configured) and the call's arguments, already checked against the signature,
/// and returns the declaration.
pub type PureCall = fn(plugin: &str, args: &FnArgs) -> anyhow::Result<Value>;

struct PureFn {
    plugin: String,
    call: PureCall,
}

#[async_trait]
impl PluginFn for PureFn {
    async fn call(&self, _ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        (self.call)(&self.plugin, &args).map(FnOutcome::from)
    }
}

/// A function of `plugin` taking only named parameters, whose body is
/// `call`. It declares nothing; its value is the call site's.
pub fn pure_fn(
    plugin: &str,
    name: &str,
    named: Vec<Param>,
    returns: ParamType,
    doc: impl Into<String>,
    call: PureCall,
) -> PluginFnDef {
    pure_fn_positional(plugin, name, vec![], named, returns, doc, call)
}

/// [`pure_fn`] with `positional` parameters before the named ones.
pub fn pure_fn_positional(
    plugin: &str,
    name: &str,
    positional: Vec<Param>,
    mut named: Vec<Param>,
    returns: ParamType,
    doc: impl Into<String>,
    call: PureCall,
) -> PluginFnDef {
    named.sort_by(|a, b| a.name.cmp(&b.name));
    PluginFnDef {
        name: name.to_string(),
        signature: FnSignature::returning(returns)
            .with_positional(positional)
            .with_named(named),
        doc: doc.into(),
        func: Arc::new(PureFn {
            plugin: plugin.to_string(),
            call,
        }),
    }
}

/// Fixtures for a vendor function's unit tests.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;
    use std::path::Path;

    /// Call `def` as the host does: arguments checked against its signature
    /// (defaults filled in), the value checked against its return type.
    pub fn call(def: &PluginFnDef, named: &[(&str, Value)]) -> anyhow::Result<Value> {
        call_with(def, vec![], named)
    }

    /// [`call`] with positional arguments.
    pub fn call_with(
        def: &PluginFnDef,
        positional: Vec<Value>,
        named: &[(&str, Value)],
    ) -> anyhow::Result<Value> {
        let display = format!("heph.test.{}", def.name);
        let (positional, named) = def.signature.validate_args(
            &display,
            positional,
            named
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )?;
        let ctx = FnCallContext {
            pkg: "p",
            root: Path::new("/ws"),
        };
        let out = futures::executor::block_on(def.func.call(&ctx, FnArgs { positional, named }))?;
        let v = out.value().clone();
        def.signature.validate_return(&display, &v)?;
        Ok(v)
    }

    /// `v` as JSON with every map's keys sorted: the same text in every
    /// process, whatever its hash seed.
    pub fn canonical(v: &Value) -> serde_json::Value {
        match v {
            Value::String(s) => serde_json::Value::String(s.clone()),
            Value::Template(t) => serde_json::Value::String(t.text().to_owned()),
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Float(f) => serde_json::json!(f),
            Value::Int(i) => serde_json::json!(i),
            Value::Uint(u) => serde_json::json!(u),
            Value::Null() => serde_json::Value::Null,
            Value::List(l) => serde_json::Value::Array(l.iter().map(canonical).collect()),
            Value::Map(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                serde_json::Value::Object(
                    keys.into_iter()
                        .filter_map(|k| m.get(k).map(|v| (k.clone(), canonical(v))))
                        .collect(),
                )
            }
            #[cfg(not(feature = "in-tree"))]
            other => serde_json::Value::String(format!("{other:?}")),
        }
    }

    const CHILD: &str = "HEPH_TEST_PURITY_CHILD";
    const LINE: &str = "heph-test-purity:";

    /// A function is pure (`docs/PLUGIN_FUNCTIONS.md`): its outcome does not
    /// depend on the environment, `$HOME` or the cwd. `render` calls the
    /// plugin's functions on fixed arguments. The calling test, `test` (its
    /// full libtest path), is run again in a child process with a cleared and
    /// rewritten environment and another cwd. Both renders must match.
    ///
    /// The child's environment holds `HOME`, `PATH` and `USER` pointing
    /// nowhere, plus `bait`: the variables the plugin's own tools read (its
    /// profile, region or config file). `bait` sets them to values a render
    /// would show if a function read them. The plugin names them, because this
    /// crate knows no tool.
    ///
    /// It runs a child process rather than `set_var`, because libtest runs a
    /// binary's tests as threads of one process.
    #[expect(clippy::panic, reason = "test fixture")]
    pub fn assert_pure_across_environments(
        test: &str,
        bait: &[(&str, &str)],
        render: impl Fn() -> serde_json::Value,
    ) {
        let here = render().to_string();
        if std::env::var_os(CHILD).is_some() {
            println!("{LINE}{here}");
            return;
        }
        #[expect(clippy::expect_used, reason = "test fixture")]
        let exe = std::env::current_exe().expect("the test binary");
        #[expect(clippy::expect_used, reason = "test fixture")]
        let out = std::process::Command::new(exe)
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", "/nonexistent/heph-purity-home")
            .env("PATH", "/nonexistent/heph-purity-path")
            .env("USER", "heph-purity")
            .envs(bait.iter().copied())
            .current_dir("/")
            .output()
            .expect("re-run the test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let there = stdout
            .lines()
            // libtest prints the test's name on the same line first.
            .find_map(|l| l.split_once(LINE).map(|(_, render)| render))
            .unwrap_or_else(|| {
                panic!(
                    "the child printed no render (status {:?}):\n{stdout}\n{}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        assert_eq!(
            here, there,
            "the same arguments gave another declaration in another environment"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{HelperField, HelperFieldType, helper_dict_ty};

    fn m(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    /// A function presenting through its own presenter returns that
    /// presenter's dict and nothing else as its `helper`. A setting the
    /// presenter does not declare, or another presenter, is outside its
    /// return type. So its own unit test fails when the function and the
    /// presenter disagree.
    #[test]
    fn a_presentation_through_one_presenter_holds_exactly_its_dict() {
        let fields = [HelperField::new("hosts", HelperFieldType::Strings)];
        let ty = presentation_ty_with(helper_dict_ty("p.x", &fields));
        let helper = |h: Value| m(&[("env", m(&[("T", s("${token}"))])), ("helper", h)]);
        let hosts = Value::List(vec![s("h")]);
        assert!(ty.matches(&helper(m(&[
            ("presenter", s("p.x")),
            ("hosts", hosts.clone())
        ]))));
        assert!(!ty.matches(&helper(m(&[("presenter", s("p.x")), ("user", s("u"))]))));
        assert!(!ty.matches(&helper(m(&[("presenter", s("p.y")), ("hosts", hosts)]))));
        // Every other function's `present` and return type name the host's
        // type, which crosses to the host by name.
        assert!(presentation_ty().has_named());
    }

    /// `pass_env`'s default is stated once, in the signature. A call that
    /// leaves `pass_env` out gets that default, a written list replaces it,
    /// `[]` passes none and `None` is refused at the call. A body reading
    /// arguments that no such signature filled in returns an error instead of
    /// passing nothing.
    #[test]
    fn pass_env_takes_the_signature_default_and_a_written_list_replaces_it() {
        fn body(_: &str, args: &FnArgs) -> anyhow::Result<Value> {
            let names = opt_pass_env(args, "heph.test.f")?;
            Ok(Value::List(names.into_iter().map(Value::String).collect()))
        }
        let def = pure_fn(
            "test",
            "f",
            vec![pass_env_param(&["B_CONFIG", "A_CONFIG"])],
            ParamType::list(ParamType::String),
            "",
            body,
        );
        let call = |named: &[(&str, Value)]| testing::call(&def, named);
        let list = |names: &[&str]| Value::List(names.iter().map(|n| s(n)).collect());

        assert_eq!(call(&[]).unwrap(), list(&["A_CONFIG", "B_CONFIG"]));
        assert_eq!(
            call(&[("pass_env", list(&["C_CONFIG"]))]).unwrap(),
            list(&["C_CONFIG"])
        );
        assert_eq!(
            call(&[("pass_env", s("C_CONFIG"))]).unwrap(),
            list(&["C_CONFIG"])
        );
        assert_eq!(call(&[("pass_env", list(&[]))]).unwrap(), list(&[]));
        let none = call(&[("pass_env", Value::Null())]).unwrap_err();
        assert!(
            format!("{none:#}").contains("argument `pass_env` expected"),
            "{none:#}"
        );

        let unfilled = body("test", &FnArgs::default()).unwrap_err();
        assert!(
            format!("{unfilled:#}").contains("`pass_env` was not filled from the signature"),
            "{unfilled:#}"
        );
    }
}
