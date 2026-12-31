//! Functions: heph calls the plugin's own, and the plugin calls those of any
//! plugin through heph.

use crate::ending::until;
use crate::harness::{PATIENCE, Record, Scenario};
use crate::link::{Link, Loaded};
use crate::runner::failures;
use anyhow::Context as _;
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, PluginFn, PluginFnDef,
};
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::provider::{outcome_from_plain, outcome_to_plain};
use plugin_test_fixture::script::DROPPED;
use serde_json::{Value as Json, json};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Notify;

/// Every value type, with both an absent value and empty ones.
pub fn values() -> Json {
    json!({
        "text": "é", "empty": "", "absent": null, "yes": true,
        "int": {"int": -1}, "uint": {"uint": 1}, "float": {"float": 1.0},
        "list": [[], {"map": {}}], "long": {"repeat": "x", "times": 5_000_000},
    })
}

/// An outcome with everything in it. In one target every part has a value, and
/// in another every part is present but empty.
fn full_outcome() -> Json {
    json!({
        "value": {"map": values()},
        "targets": [{
            "name": "t", "driver": "d", "labels": ["l"], "transitive": {"map": {}},
            "approval": {"required": true, "notice": ["n"]}, "config": values(),
            "doc": "D", "params": [["p", "dflt"], ["q", null]],
            "attach": [{"files": ["f"], "line": 3, "pattern": "x", "bind": {"q": "v"}}],
            "endpoints": [{"name": "e", "protocol": "http", "port": 80, "program": "g"}],
        }, {
            "name": "", "driver": "", "labels": [""], "transitive": null,
            "approval": {"required": false, "notice": [""]}, "config": {"": null},
            "doc": "", "params": [["", ""]],
            "attach": [{"files": [""], "line": 0, "pattern": "", "bind": {"": ""}}, {}],
            "endpoints": [{"name": "", "protocol": "", "port": 0, "program": ""}, {}],
        }],
        "states": [{"provider": "o", "args": {"k": "v"}}],
    })
}

pub fn function<'a>(l: &'a Loaded, name: &str) -> &'a PluginFnDef {
    l.functions
        .iter()
        .find(|f| f.name == name)
        .expect("a function the script declares")
}

pub async fn call(f: &dyn PluginFn) -> anyhow::Result<Json> {
    let ctx = FnCallContext {
        pkg: "p/q",
        root: Path::new("/ws"),
    };
    let args = FnArgs {
        positional: Plain::from_plain(&json!([{"int": 1}]))?,
        named: Plain::from_plain(&values())?,
    };
    f.call(&ctx, args).await.map(|o| outcome_to_plain(&o))
}

pub async fn functions(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("functions")?;
    let signature = json!({
        "positional": [{"name": "a", "ty": {"List": "String"}, "default": {"int": 1}}],
        "named": [{"name": "b", "ty": {"Union": ["Null", {"Map": "Int"}]}}],
        "variadic": {"name": "rest", "ty": "Bool"},
        "returns": {"Struct": [{"name": "f", "ty": {"Literal": "x"}}]},
    });
    let sample = |steps: Json| json!({"signature": signature, "doc": "Says it.", "call": steps});
    let script = json!({"functions": {
        "answers": sample(json!([{"reply": full_outcome()}])),
        "fails": sample(json!([{"error": {"frames": ["outer", "inner"]}}])),
        "cycles": sample(json!([{"error": {"frames": ["outer"], "typed": {"cycle": ["//a:b", "//a:c"]}}}])),
        "panics": sample(json!([{"panic": "the script says so"}])),
        "calls_back": sample(json!([
            {"call_function": {"plugin": "x", "name": "y", "pkg": "p", "positional": [], "named": {}}},
            {"fail_with_last": null},
        ])),
    }});
    let options = json!({"n": 1, "f": 1.5, "none": null, "list": [], "map": {"k": [true, ""]}});
    let loaded = s.load(link, &script, options)?;
    for name in ["answers", "fails", "cycles", "panics", "calls_back"] {
        let f = function(&loaded, name);
        if name == "answers" {
            let decl = json!({"signature": f.signature.to_plain(), "doc": f.doc});
            s.got("declaration", Ok(decl));
        }
        let r = call(&*f.func).await;
        s.got(name, r);
    }
    s.check(loaded).await
}

/// A function on heph's side, of the plugin `x`. It records what it is asked,
/// then acts on `says`: `{"reply": …}` and `{"error": …}` are its result,
/// `"never"` never answers, and `"waits"` answers after `goes_on`.
struct Hephs {
    record: Record,
    name: String,
    says: Json,
    goes_on: Arc<Notify>,
}

/// Records that a call of heph's function was dropped before it ended. The flag
/// is true once the call has ended.
struct Asked<'a>(&'a Hephs, bool);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if !self.1 && !std::thread::panicking() {
            self.0.record.push(json!({"let_go": self.0.name}));
        }
    }
}

#[async_trait::async_trait]
impl PluginFn for Hephs {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let FnCallContext { pkg, root } = ctx;
        let FnArgs { positional, named } = args;
        self.record.push(json!({"asked": self.name, "of": {
            "pkg": pkg, "root": root.to_path_buf().to_plain(),
            "positional": positional.to_plain(), "named": named.to_plain(),
        }}));
        let mut asked = Asked(self, false);
        if self.says == "never" {
            std::future::pending::<()>().await;
        }
        if self.says == "waits" {
            self.goes_on.notified().await;
        }
        asked.1 = true;
        match self.says.get("error") {
            Some(e) => Err(self.record.fails("function", e)),
            None => outcome_from_plain(self.says.get("reply").unwrap_or(&Json::Null)),
        }
    }
}

/// The registry that an engine has once every plugin is loaded. It holds the
/// functions in `plugins`, and one [`Hephs`] for each name in `says`.
fn every_function(
    s: &Scenario,
    plugins: Vec<PluginFnDef>,
    says: &Json,
    goes_on: &Arc<Notify>,
) -> anyhow::Result<Arc<FunctionRegistry>> {
    let hephs = says.as_object().into_iter().flatten().map(|(name, says)| {
        Ok(PluginFnDef {
            name: name.clone(),
            // No call below follows this signature.
            signature: Plain::from_plain(&json!({
                "positional": [{"name": "a", "ty": "Bool"}], "returns": "Bool",
            }))?,
            doc: String::new(),
            func: Arc::new(Hephs {
                record: s.record.clone(),
                name: name.clone(),
                says: says.clone(),
                goes_on: Arc::clone(goes_on),
            }),
        })
    });
    let hephs = hephs.collect::<anyhow::Result<_>>()?;
    let mut all = FunctionRegistry::default();
    all.insert("x", hephs)?;
    all.insert("fixture", plugins)?;
    Ok(Arc::new(all))
}

/// Calls the plugin's function `name`, and records how that ends.
async fn asks(s: &Scenario, all: &FunctionRegistry, name: &str) -> anyhow::Result<()> {
    let ctx = FnCallContext {
        pkg: "p",
        root: Path::new("/ws"),
    };
    let args = FnArgs {
        positional: Vec::new(),
        named: Plain::from_plain(&json!({}))?,
    };
    let func = &all.resolve("fixture", name)?.func;
    let done = tokio::time::timeout(PATIENCE, func.call(&ctx, args)).await;
    let done = done.with_context(|| format!("{name} never ends"))?;
    s.got(name, done.map(|o| outcome_to_plain(&o)));
    Ok(())
}

/// The body of a step that calls `plugin`'s function `name` without arguments.
fn of(plugin: &str, name: &str) -> Json {
    json!({"plugin": plugin, "name": name, "pkg": "p"})
}

/// A function of the plugin's that plays `steps`.
fn plays(steps: Json) -> Json {
    json!({"signature": {"returns": "Null"}, "call": steps})
}

/// What the plugin asks of heph's functions, and what it gets from them. Its own
/// call then fails with the error, ignores it, or takes over the outcome. The
/// plugin also asks before the functions are there, and after the engine is gone.
pub async fn function_calls(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("function_calls")?;
    let own = |name: &str| {
        json!({"reply": {
            "value": name, "targets": [{"name": name, "driver": "d"}],
            "states": [{"provider": name}],
        }})
    };
    let mut says = json!({
        "all": {"reply": full_outcome()},
        "empties": {"reply": {"value": {"map": {}}, "targets": [{}], "states": [{}]}},
        "nothing": null,
        "declares": own("x's"),
    });
    let fails = |plugin: &str, name: &str| {
        plays(json!([{"call_function": of(plugin, name)}, {"fail_with_last": null}]))
    };
    let empties = json!({"plugin": "x", "name": "empties", "pkg": "", "root": "hex:2fff",
                         "positional": [null], "named": {"": null}});
    let mut functions = json!({
        "asks_all": plays(json!([{"call_function": {
            "plugin": "x", "name": "all", "pkg": "é/q", "root": "/else",
            "positional": [{"int": 1}, {"map": values()}], "named": values(),
        }}])),
        "asks_empties": plays(json!([{"call_function": empties}])),
        "asks_nothing": fails("x", "nothing"),
        "no_plugin": fails("y", "all"),
        "no_function": fails("fixture", "all"),
        "goes_on": plays(json!([{"call_function": of("x", "fails")}, {"reply": {"value": "fine"}}])),
        "leaves_out": plays(json!([{"call_function": of("x", "declares")}, own("mine")])),
        "takes_over": plays(json!([{"absorb": of("x", "declares")}, own("mine")])),
        "outer": plays(json!([{"absorb": of("fixture", "takes_over")}, own("outer")])),
    });
    let (Some(hephs), Some(plugins)) = (says.as_object_mut(), functions.as_object_mut()) else {
        anyhow::bail!("two objects");
    };
    let mut names: Vec<String> = plugins.keys().cloned().collect();
    for (addr, steps) in failures().as_object().into_iter().flatten() {
        let name = addr.trim_start_matches("//p:");
        let error = steps.get(0).context("the failure's one step")?;
        hephs.insert(name.to_owned(), error.clone());
        plugins.insert(format!("asks_{name}"), fails("x", name));
        names.push(format!("asks_{name}"));
    }
    let in_create = json!([{"call_function": of("x", "declares")}]);
    let script = json!({"create": in_create, "functions": functions});

    let mut loaded = s.load(link, &script, json!({}))?;
    s.got("create", Ok(json!("before every plugin is loaded")));
    let own = std::mem::take(&mut loaded.functions);
    let all = every_function(&s, own, &says, &Arc::default())?;
    asks(&s, &all, "asks_nothing").await?;
    anyhow::ensure!(s.functions.seal(&all), "the functions were there already");
    s.got("sealed", Ok(Json::Null));
    for name in &names {
        asks(&s, &all, name).await?;
    }
    let late = s.load(link, &script, json!({}))?;
    s.got("create", Ok(json!("after every plugin was loaded")));

    // A call that outlives the engine.
    let kept = Arc::clone(&all.resolve("fixture", "asks_nothing")?.func);
    drop(all);
    let r = call(&*kept).await;
    s.got("without an engine", r);
    s.check((loaded, late, kept)).await
}

/// An outcome with everything in it, in every way that the plugin can ask for
/// one: while it is created, from a function that answers something else, and
/// from a function that takes over what was declared.
pub async fn function_calls_outcomes(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("function_calls_outcomes")?;
    let says = json!({"all": {"reply": full_outcome()}});
    let hephs = every_function(&s, Vec::new(), &says, &Arc::default())?;
    anyhow::ensure!(s.functions.seal(&hephs), "the functions were there already");

    let asks_all = |way: &str| json!([{way: of("x", "all")}]);
    let ways = ["call_function", "absorb"];
    let functions: serde_json::Map<String, Json> = ways
        .iter()
        .map(|way| ((*way).to_owned(), plays(asks_all(way))))
        .collect();
    let script = json!({"create": asks_all("call_function"), "functions": functions});
    let loaded = s.load(link, &script, json!({}))?;
    for way in ways {
        let r = call(&*function(&loaded, way).func).await;
        s.got(way, r);
    }
    s.check((loaded, hephs)).await
}

/// Calls that wait for heph's functions. heph drops one call. Two run at the same
/// time, and the first of them ends last. One calls a function that panics.
pub async fn function_calls_let_go(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("function_calls_let_go")?;
    let says = json!({"never": "never", "waits": "waits", "answers": null,
                      "panics": {"error": {"panic": null}}});
    let names = ["never", "waits", "answers", "panics"];
    let functions: serde_json::Map<String, Json> = names
        .iter()
        .map(|name| {
            let steps = json!([{"call_function": of("x", name)}, {"fail_with_last": null}]);
            let steps = match *name {
                "waits" | "answers" => json!([{"call_function": of("x", name)}]),
                _ => steps,
            };
            ((*name).to_owned(), plays(steps))
        })
        .collect();
    let goes_on = Arc::new(Notify::new());
    let mut loaded = s.load(link, &json!({"functions": functions}), json!({}))?;
    let own = std::mem::take(&mut loaded.functions);
    let all = every_function(&s, own, &says, &goes_on)?;
    anyhow::ensure!(s.functions.seal(&all), "the functions were there already");

    let from = s.here()?;
    until(asks(&s, &all, "never"), s.seen("/asked", "never")).await?;
    s.says(DROPPED, from).await?;
    s.seen("/let_go", "never").await?;

    let meanwhile = async {
        s.seen("/asked", "waits").await?;
        asks(&s, &all, "answers").await?;
        goes_on.notify_one();
        Ok(())
    };
    futures::future::try_join(asks(&s, &all, "waits"), meanwhile).await?;

    asks(&s, &all, "panics").await?;
    asks(&s, &all, "answers").await?;
    s.check((loaded, all)).await
}
