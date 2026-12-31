//! The host of the docs' example, and a guest on it.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use host_api::{
    Adapter, AdapterHost, AdapterInfo, ComponentKind, ComponentParts, Components, Guest,
    GuestFiles, PluginTree, RequiresError, WalkIgnore,
};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionCaller, FunctionSlot, PluginFn, PluginFnDef,
};
use plugin_abi::convert::asset::{Asset, Facts};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

struct Lines;

impl Adapter for Lines {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new("lines", &[ComponentKind::Functions], "API level 1")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(n) => Err(RequiresError::Unmet(format!(
                "requires text.lines API level {n}; this host has 1"
            ))),
            None => Err(RequiresError::Misshapen(
                "host.requires for text.lines must be a number".into(),
            )),
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let mut made = Components::default();
        for line in guest
            .files
            .read_text(guest.entry(ComponentKind::Functions)?)?
            .lines()
        {
            let (name, text) = line
                .split_once(" = ")
                .ok_or_else(|| anyhow::anyhow!("no ` = ` in {line:?}"))?;
            made.functions.push(constant(name, text)); // an ordinary PluginFnDef
        }
        Ok(made)
    }
}

/// A function that takes nothing and returns `text`.
fn constant(name: &str, text: &str) -> PluginFnDef {
    let signature = FnSignature::returning(ParamType::String);
    PluginFnDef::new(name, signature, Arc::new(Constant(text.to_owned())))
}

struct Constant(String);

#[async_trait]
impl PluginFn for Constant {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}

/// A host that learns the parameters of a function from the guest's file:
/// `join who mark` is a function `join` that takes `who` and `mark`.
struct Joins;

impl Adapter for Joins {
    fn info(&self) -> AdapterInfo {
        Lines.info()
    }

    fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
        Ok(())
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let text = guest
            .files
            .read_text(guest.entry(ComponentKind::Functions)?)?;
        let mut words = text.split_whitespace().map(str::to_owned);
        let name = words.next().context("no function")?;
        let params: Vec<String> = words.collect();
        let named = params
            .iter()
            .map(|param| Param::required(param.clone(), ParamType::String));
        let signature = FnSignature::returning(ParamType::String).with_named(named.collect());
        let mut made = Components::default();
        let join = Arc::new(Join(params));
        made.functions.push(PluginFnDef::new(name, signature, join));
        Ok(made)
    }
}

/// Joins its arguments, in the order of the parameters in the file.
struct Join(Vec<String>);

#[async_trait]
impl PluginFn for Join {
    async fn call(&self, _: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let mut joined = String::new();
        for param in &self.0 {
            match args.named.get(param) {
                Some(Value::String(text)) => joined.push_str(text),
                other => anyhow::bail!("`{param}` is {other:?}"),
            }
        }
        Ok(Value::String(joined).into())
    }
}

/// Before any plugin is loaded, nothing can be called.
struct NoneYet(Arc<FunctionSlot>);

#[async_trait]
impl FunctionCaller for NoneYet {
    async fn call(
        &self,
        _: &str,
        _: &str,
        _: &FnCallContext<'_>,
        _: FnArgs,
    ) -> anyhow::Result<FnOutcome> {
        self.0.get().map(|_| Value::Null().into())
    }
}

/// The plugin `greet`, whose one file is `greet.txt`.
fn greet(dir: &Path, text: &str) -> Guest {
    let path = dir.join("greet.txt");
    std::fs::write(&path, text).expect("write");
    let facts = Facts {
        sha256: None,
        executable: false,
    };
    let tree = PluginTree::from_asset("greet.txt", Asset::File { path, facts }).expect("a tree");
    let entries = [(ComponentKind::Functions, "greet.txt".to_owned())];
    let files = GuestFiles::new("greet", "1.0.0", json!(1), entries, [tree]).expect("its files");
    Guest::new(
        files,
        Default::default(),
        dir.to_owned(),
        dir.join("state"),
        WalkIgnore::default(),
        Arc::new(NoneYet(FunctionSlot::new())),
    )
}

fn started(adapter: impl Adapter + 'static, text: &str) -> anyhow::Result<ComponentParts> {
    let dir = tempfile::tempdir()?;
    let host = AdapterHost::new(Arc::new(adapter))?;
    host.start(greet(dir.path(), text))
}

#[test]
fn the_example_of_the_docs_runs_a_guest() {
    let parts = started(Lines, "hello = Hello, world\nbye = Bye = bye\n").expect("the guest");
    let context = FnCallContext::new("", Path::new("/"));
    let functions = parts.functions.iter().map(|function| {
        let called = function.func.call(&context, FnArgs::default());
        let answered = futures::executor::block_on(called).expect("an answer");
        (function.name.as_str(), answered.value().clone())
    });
    let text = |text: &str| Value::String(text.to_owned());
    let expected = [("hello", text("Hello, world")), ("bye", text("Bye = bye"))];
    assert_eq!(functions.collect::<Vec<_>>(), expected);

    let why = started(Lines, "hello\n").expect_err("no value");
    assert_eq!(why.to_string(), "no ` = ` in \"hello\"");
}

#[test]
fn names_known_at_run_time() {
    let parts = started(Joins, "join who mark\n").expect("the guest");
    let [join] = parts.functions.as_slice() else {
        panic!("one function");
    };
    let shown = join.signature.render(&join.name);
    assert_eq!(shown, "join(who: string, mark: string) -> string");

    // heph calls a function like this: it binds the arguments to the signature, and then calls.
    let call = |named: &[(&str, &str)]| {
        let named = named
            .iter()
            .map(|&(name, text)| (name.to_owned(), Value::String(text.to_owned())))
            .collect();
        let (positional, named) = join.signature.validate_args(&join.name, vec![], named)?;
        let args = FnArgs::default()
            .with_positional(positional)
            .with_named(named);
        let context = FnCallContext::new("", Path::new("/"));
        let answered = futures::executor::block_on(join.func.call(&context, args))?;
        anyhow::Ok(answered.value().clone())
    };
    let joined = call(&[("mark", "!"), ("who", "you")]).expect("an answer");
    assert_eq!(joined, Value::String("you!".to_owned()));

    let wrong = call(&[("who", "you"), ("mark", "!"), ("marc", "?")]);
    let why = wrong.expect_err("no such parameter").to_string();
    assert_eq!(why, "join: unknown keyword argument `marc`");
    let why = call(&[("who", "you")]).expect_err("no `mark`").to_string();
    assert_eq!(why, "join: missing required argument `mark`");
}

#[test]
fn the_example_of_the_docs_judges_requires() {
    let host = AdapterHost::new(Arc::new(Lines)).expect("a host");
    let judged = |requires| host.check_requires("greet", &requires);
    assert_eq!(judged(json!(1)), Ok(()));
    let unmet = judged(json!(2)).expect_err("too new");
    assert!(matches!(unmet, RequiresError::Unmet(_)));
    assert_eq!(
        unmet.to_string(),
        "requires text.lines API level 2; this host has 1"
    );
    for misshapen in [json!("1"), json!(null), json!(-1)] {
        let why = judged(misshapen).expect_err("no number");
        assert!(matches!(why, RequiresError::Misshapen(_)), "{why}");
    }
}
