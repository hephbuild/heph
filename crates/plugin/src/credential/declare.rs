//! What a vendor plugin's BUILD functions return: credential source and
//! presentation declarations, as the plain dicts the `auth` plugin parses (D3).
//!
//! A first-party vendor plugin ships presenters and pure functions, and no
//! source of its own. A function such as `heph.aws.sso_profile` or
//! `heph.gcp.access_token` expands to an `exec` source over a tool the user
//! declares, holding the vendor's conventions: the argv, the field map, a
//! literal username, a ttl under the token's life. The expansion is the dict
//! `heph.auth.exec(...)` returns for the same arguments, so it parses, keys and
//! runs exactly as the hand-written source (I2 for first-party code). Each
//! vendor plugin pins its dicts in a unit test, and the engine's golden test
//! pins their resolution keys against the hand-written calls.
//!
//! The builder lives in the SDK because a plugin may not reach into another
//! plugin's crate. The alternative, calling `heph.auth.exec` through a
//! [`FunctionCaller`](crate::function::FunctionCaller), keeps `auth`'s code the
//! only writer of the dict, but costs a cdylib a host round trip per call and
//! the function needs the caller at construction. The dict is small, and the
//! tests above hold it equal to `auth`'s.

use crate::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use crate::htspec::FromSpecValue;
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use std::collections::HashMap;
use std::sync::Arc;

/// The key `heph.auth.literal(v)` returns its value under, and the one a
/// literal serializes under in the resolution key (D21).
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
/// and return type. Looser than `auth`'s own type on purpose: it names the
/// four keys, and `helper` is a presenter component or a dict naming one
/// under `presenter` beside that presenter's config. The config's keys are
/// the presenter's, which checks them when the credential is parsed, so a
/// setting a presenter adds later is not refused here first.
pub fn presentation_ty() -> ParamType {
    let setting = ParamType::union(vec![
        ParamType::String,
        ParamType::Bool,
        ParamType::Int,
        ParamType::list(ParamType::String),
    ]);
    ParamType::strukt(vec![
        ("env", ParamType::map(ParamType::String)),
        ("files", ParamType::map(ParamType::String)),
        (
            "helper",
            ParamType::union(vec![ParamType::String, ParamType::map(setting.clone())]),
        ),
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

    /// Material field `field` fixed to `value` (D21): not material, part of
    /// the resolution key.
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

    /// One more tool target address.
    pub fn tool(mut self, addr: &str) -> Self {
        self.tools.push(Value::String(addr.to_string()));
        self
    }

    /// The material kind the source yields (D4), by its registered name: the
    /// host looks it up among the registered kinds when it checks the
    /// credential.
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

/// The pure body of a vendor function: the plugin's name (as configured) and
/// the call's arguments, already checked against the signature, in; the
/// declaration out.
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
    named.sort_by_key(|p| p.name);
    PluginFnDef {
        name: name.to_string(),
        signature: FnSignature {
            positional,
            named,
            variadic: None,
            returns,
        },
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
        }
    }

    const CHILD: &str = "HEPH_TEST_PURITY_CHILD";
    const LINE: &str = "heph-test-purity:";

    /// A function is pure (`docs/PLUGIN_FUNCTIONS.md`): its outcome does not
    /// depend on the environment, `$HOME` or the cwd. `render` calls the
    /// plugin's functions on fixed arguments; this test, `test` (its full
    /// libtest path), is run again in a child process with a cleared and
    /// rewritten environment and another cwd, and both renders must match.
    ///
    /// A re-executed process rather than `set_var`: libtest runs a binary's
    /// tests as threads of one process.
    #[expect(clippy::panic, reason = "test fixture")]
    pub fn assert_pure_across_environments(test: &str, render: impl Fn() -> serde_json::Value) {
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
            .env("AWS_PROFILE", "heph-purity")
            .env("AWS_REGION", "heph-purity-1")
            .env("AWS_CONFIG_FILE", "/nonexistent/heph-purity-aws")
            .env("CLOUDSDK_CORE_PROJECT", "heph-purity")
            .env("CLOUDSDK_CONFIG", "/nonexistent/heph-purity-gcloud")
            .env("KUBECONFIG", "/nonexistent/heph-purity-kubeconfig")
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
