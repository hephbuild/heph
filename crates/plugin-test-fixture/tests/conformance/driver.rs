//! The drivers: what each declares, and how a spec becomes a def.

use crate::functions::values;
use crate::harness::Scenario;
use crate::link::{Link, Loaded};
use anyhow::Context as _;
use hcore::hasync::StdCancellationToken;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::driver::{ApplyTransitiveRequest, ConfigRequest, ParseRequest};
use plugin_test_fixture::plain::Plain;
use serde_json::{Value as Json, json};

/// Driver `name` as the engine holds it.
pub fn of<'a>(loaded: &'a Loaded, name: &str) -> anyhow::Result<&'a dyn ManagedDriver> {
    let found = loaded.drivers.iter().find(|(n, _)| n == name);
    Ok(&*found
        .with_context(|| format!("the script's driver {name}"))?
        .1)
}

/// What the driver says of itself, through every method that says it.
pub fn declaration(d: &dyn ManagedDriver) -> anyhow::Result<Json> {
    Ok(json!({
        "name": d.config(ConfigRequest {})?.name,
        "schema": d.schema().to_plain(),
        "streams_log": d.streams_log(),
        "arms_run_clock": d.arms_run_clock(),
        "forwards_transitive": d.forwards_transitive(),
        "supports_shell": d.supports_shell(),
    }))
}

/// A def with every field set, and every arm of every enum in it.
pub fn full_def() -> Json {
    let origins = [
        "Unspecified",
        "Deps",
        "RuntimeDeps",
        "HashDeps",
        "Tools",
        "Scratch",
        "Credentials",
        "Read",
        "Src",
        "Runner",
        "RuntimeRead",
        "Driver",
    ];
    let mut inputs: Vec<Json> = origins
        .iter()
        .map(
            |o| json!({"ref": {"ref": "//p:dep"}, "mode": "Standard", "origin": o, "origin_id": o}),
        )
        .collect();
    inputs.push(json!({
        "ref": {"ref": "//p:tool@a=1", "output": "o", "filters": ["f"]}, "mode": "Tool",
        "origin_id": "tool|0", "annotations": {"k": "v"}, "hashed": true, "runtime": true,
        "origin": "Tools",
    }));
    inputs.push(json!({
        "ref": {"ref": "//p:link", "output": ""}, "mode": "Link", "origin": "Deps",
        "origin_id": "dep|0",
    }));
    let path = |content: Json, codegen: Json| json!({"content": content, "codegen_tree": codegen});
    json!({
        "addr": "//p:t@a=1", "labels": ["l", ""], "raw_def": {"cfg": values()},
        "inputs": inputs,
        "outputs": [
            {"group": "", "paths": [path(json!({"FilePath": "out"}), json!("None")),
                                    path(json!({"DirPath": "d"}), json!("Copy")),
                                    path(json!({"Glob": "**/*.x"}),
                                         json!({"InPlace": {"write_on_failure": true}}))]},
            {"group": "g", "paths": [{"content": {"FilePath": "in"}, "collect": true,
                                      "codegen_tree": {"InPlace": {"write_on_failure": false}}}]},
            {"group": "none", "paths": []},
        ],
        "failure_outputs": [{"group": "f", "paths": [{"Glob": "*.log"}]}],
        "support_files": [path(json!({"FilePath": "s"}), json!("None"))],
        "cache": {"enabled": true, "remote_enabled": true, "history": 3,
                  "max_age_local": 60_000, "dependents_key": "Hashin"},
        "entrypoint": {"accepts_args": true, "workdir": "TreePackage", "offers_pty": true},
        "pty": true, "hash": "hex:00ff10", "transparent": true,
        "resources": {"cpu": "2", "memory": "4G"}, "demand": {"cpu": 2000}, "timeout": 1500,
        "strict_references": true,
    })
}

/// [`full_def`] with inputs as heph's own drivers write them. Each kind of input has the flags and the
/// annotations of that kind, and each way to stage an input is there once. No input is a link: only
/// this fixture makes links, and the interface does not have them.
pub fn full_def_of_heph() -> Json {
    let origins = [
        ("Unspecified", false, false, json!({})),
        ("Deps", true, true, json!({"read_only": "true", "k": "v"})),
        ("RuntimeDeps", false, true, json!({"read_only": "false"})),
        ("HashDeps", true, false, json!({})),
        ("Scratch", false, false, json!({"scratch": "true"})),
        ("Credentials", false, false, json!({"credential": "true"})),
        ("Read", true, true, json!({})),
        ("Src", true, true, json!({"heph.deferred.src": ""})),
        ("Runner", true, false, json!({})),
        ("RuntimeRead", false, false, json!({})),
        ("Driver", true, true, json!({"source_map": "true"})),
    ];
    let mut inputs: Vec<Json> = origins
        .iter()
        .map(|(origin, hashed, runtime, notes)| {
            // The empty name selects the output group that has no name.
            let output = (*origin == "Deps").then_some("");
            json!({"ref": {"ref": "//p:dep", "output": output}, "mode": "Standard", "origin": origin,
                   "origin_id": origin, "hashed": hashed, "runtime": runtime, "annotations": notes})
        })
        .collect();
    inputs.push(json!({
        "ref": {"ref": "//p:tool@a=1", "output": "o", "filters": ["f"]}, "mode": "Tool",
        "origin": "Tools", "origin_id": "tool|0", "hashed": true, "runtime": true,
        "annotations": {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools",
                        "tool_hint": "try it"},
    }));
    with(&full_def(), &json!({"inputs": inputs}))
}

/// What every kind of dependency passes on, without a link and without a variable that is appended to.
/// Only this fixture makes those two, and the interface does not have them.
fn full_sandbox_of_heph() -> Json {
    json!({
        "tools": [{"ref": {"ref": "//p:tool", "output": "o", "filters": ["f"]}, "group": "g",
                   "hash": true, "id": "i"}, {"ref": {"ref": "//p:tool"}}],
        "deps": [{"ref": {"ref": "//p:dep", "output": ""}, "mode": "None", "group": "g",
                  "runtime": true, "hash": true, "id": "j"},
                 {"ref": {"ref": "//p:dep"}, "mode": "None"}],
        "env": {"A": {"value": {"Literal": ""}, "hash": true}, "B": {"value": "Pass"}},
    })
}

/// Object `a` with the keys of `b`.
pub fn with(a: &Json, b: &Json) -> Json {
    let both = [a, b].into_iter().filter_map(Json::as_object).flatten();
    Json::Object(both.map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// A def with only what every def has, and `more`.
pub fn def(addr: &str, more: &Json) -> Json {
    let bare = json!({"addr": addr, "raw_def": null, "hash": "hash",
                      "cache": {"dependents_key": "Hashout"}});
    with(&bare, more)
}

/// A def in which each optional part is present but empty.
pub fn empty_def() -> Json {
    json!({
        "addr": "//p:empty", "raw_def": {}, "hash": "",
        "inputs": [{"ref": {"ref": "//p:dep", "output": "", "filters": []}, "mode": "Standard",
                    "origin": "Deps", "origin_id": "i"}],
        "outputs": [{"group": "", "paths": []}], "failure_outputs": [{"group": "", "paths": []}],
        "cache": {"dependents_key": "Hashout"},
        "entrypoint": {"workdir": "Caller"},
    })
}

/// Defs whose entrypoint has a `workdir` that no other def in this file has.
pub fn elsewhere() -> [(&'static str, Json); 2] {
    [("//p:sandbox", "Sandbox"), ("//p:tree_root", "TreeRoot")]
        .map(|(addr, dir)| (addr, def(addr, &json!({"entrypoint": {"workdir": dir}}))))
}

/// A def with an input that has the name its target gave the dependency.
pub fn named_dep() -> Json {
    let input = json!({"ref": {"ref": "//p:dep"}, "mode": "Standard", "origin": "Deps",
                       "origin_id": "i", "dep_name": "d"});
    def("//p:named", &json!({"inputs": [input]}))
}

/// A def with an input whose `origin_id` is empty.
fn no_origin_id() -> Json {
    let input = json!({"ref": {"ref": "//p:dep"}, "mode": "Standard", "origin": "Deps"});
    def("//p:unnamed", &json!({"inputs": [input]}))
}

/// Each way a call can fail, by the target's name.
fn failures() -> Json {
    json!({
        "//p:fails": [{"error": {"frames": ["outer", "inner"]}}],
        "//p:cycles": [{"error": {"frames": ["outer"], "typed": {"cycle": ["//a:b", "//a:c"]}}}],
        "//p:diagnosed": [{"error": {"frames": ["evaluating"], "typed": {"diagnostic":
            {"message": "bad name", "file": "p/x.go", "snippet": "x = y", "hint": "z"}}}}],
        "//p:exits": [{"error": {"frames": ["outer"], "typed": {"exit": 3}}}],
        "//p:panics": [{"panic": "the script says so"}],
    })
}

const FAILURES: [&str; 5] = [
    "//p:fails",
    "//p:cycles",
    "//p:diagnosed",
    "//p:exits",
    "//p:panics",
];

pub async fn parse(d: &dyn ManagedDriver, spec: &Json) -> anyhow::Result<Json> {
    let req = ParseRequest {
        request_id: "r".to_owned(),
        target_spec: Plain::from_plain(spec)?,
    };
    let r = d.parse(req, &StdCancellationToken::new()).await?;
    Ok(r.target_def.to_plain())
}

/// How a spec becomes a def, and what a driver declares.
pub async fn drivers(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("drivers")?;
    let replies = json!({
        "//p:t@a=1": [{"reply": full_def()}], "//p:bare": [{"reply": def("//p:bare", &Json::Null)}],
        "//p:empty": [{"reply": empty_def()}], "//p:named": [{"reply": named_dep()}],
        "//p:unnamed": [{"reply": no_origin_id()}],
    });
    let replies = elsewhere().iter().fold(replies, |all, (addr, def)| {
        with(&all, &json!({*addr: [{"reply": def}]}))
    });
    let schema = json!({
        "fields": [
            {"name": "a", "ty": {"List": "String"}, "doc": "Says it.", "required": true},
            {"name": "b", "ty": {"Union": ["Null", {"Map": "Int"}]}, "deferred": true},
        ],
        "accepts_deferred": true,
    });
    let script = json!({"drivers": {
        "d": {"schema": schema, "arms_run_clock": true, "streams_log": false,
              "forwards_transitive": true, "parse": with(&failures(), &replies)},
        "e": {},
    }});
    let loaded = s.load(link, &script, json!({}))?;
    for name in ["d", "e"] {
        s.got(
            &format!("declaration {name}"),
            declaration(of(&loaded, name)?),
        );
    }
    let d = of(&loaded, "d")?;
    let full = json!({
        "addr": "//p:t@a=1", "driver": "d", "config": values(), "labels": ["l", ""],
        "transitive": {
            "tools": [{"ref": {"ref": "//p:tool", "output": "o", "filters": ["f"]},
                       "group": "g", "hash": true, "id": "i"}, {"ref": {"ref": "//p:tool"}}],
            "deps": [{"ref": {"ref": "//p:dep"}, "mode": "Link", "group": "g",
                      "runtime": true, "hash": true, "id": "j"},
                     {"ref": {"ref": "//p:dep", "output": ""}, "mode": "None"}],
            "env": {"A": {"value": {"Literal": ""}, "hash": true, "append": true,
                          "append_prefix": ":"},
                    "B": {"value": "Pass"}},
        },
        "approval": {"required": true, "notice": ["n"]},
        "source": {"file": "p/x", "call": [1, 2, 3, 4]},
    });
    let empty = json!({"addr": "//p:empty", "driver": "d", "config": {"k": null},
                       "approval": {"required": false, "notice": []}});
    let more = [
        "//p:bare",
        "//p:named",
        "//p:unnamed",
        "//p:sandbox",
        "//p:tree_root",
    ]
    .into_iter();
    let bare = more
        .chain(FAILURES)
        .map(|addr| (addr, json!({"addr": addr, "driver": "d"})));
    for (addr, spec) in [("//p:t", full), ("//p:empty", empty)]
        .into_iter()
        .chain(bare)
    {
        let r = parse(d, &spec).await;
        s.got(addr, r);
    }
    s.check(loaded).await
}

/// The target of [`drivers`], with everything that a target of heph's own drivers can have.
pub async fn drivers_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("drivers_full")?;
    let parse_it = json!({"//p:t@a=1": [{"reply": full_def_of_heph()}]});
    let loaded = s.load(
        link,
        &json!({"drivers": {"d": {"parse": parse_it}}}),
        json!({}),
    )?;
    let spec = json!({
        "addr": "//p:t@a=1", "driver": "d", "config": values(), "labels": ["l", ""],
        "transitive": full_sandbox_of_heph(),
        "approval": {"required": true, "notice": ["n"]},
        "source": {"file": "p/x", "call": [1, 2, 3, 4]},
    });
    s.got("//p:t", parse(of(&loaded, "d")?, &spec).await);
    s.check(loaded).await
}

/// `def` after `d` has applied `sandbox` to it, which is what its dependencies pass on.
pub async fn apply(d: &dyn ManagedDriver, def: &Json, sandbox: &Json) -> anyhow::Result<Json> {
    let req = ApplyTransitiveRequest {
        request_id: "r".to_owned(),
        target_def: Plain::from_plain(def)?,
        sandbox: Plain::from_plain(sandbox)?,
    };
    let r = d
        .apply_transitive(req, &StdCancellationToken::new())
        .await?;
    Ok(r.target_def.to_plain())
}

/// What a target's dependencies pass on, applied to its def.
pub async fn transitive(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("transitive")?;
    let script = json!({"drivers": {"d": {"apply_transitive": with(
        &failures(),
        // A target without a reply gets its def back as the plugin received it.
        &json!({"//p:bare": [{"reply": empty_def()}]}),
    )}}});
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;
    let sandbox = json!({
        "tools": [{"ref": {"ref": "//p:tool", "output": "o", "filters": ["f"]}, "group": "g",
                   "hash": true, "id": "i"}, {"ref": {"ref": "//p:tool"}}],
        "deps": [{"ref": {"ref": "//p:dep", "output": ""}, "mode": "Link", "group": "g",
                  "runtime": true, "hash": true, "id": "j"},
                 {"ref": {"ref": "//p:dep"}, "mode": "None"}],
        "env": {"A": {"value": {"Literal": ""}, "hash": true, "append": true, "append_prefix": ":"},
                "B": {"value": "Pass"}},
    });
    let calls = [
        ("echoed", full_def(), &sandbox),
        ("echoed empty", empty_def(), &Json::Null),
        ("echoed bare", def("//p:plain", &Json::Null), &Json::Null),
        ("replaced", def("//p:bare", &Json::Null), &Json::Null),
        ("named", named_dep(), &Json::Null),
        ("unnamed", no_origin_id(), &Json::Null),
    ];
    let elsewhere = elsewhere().map(|(addr, def)| (addr, def, &Json::Null));
    let failing = FAILURES.map(|addr| (addr, def(addr, &Json::Null), &Json::Null));
    for (what, def, sandbox) in calls.into_iter().chain(elsewhere).chain(failing) {
        s.got(what, apply(d, &def, sandbox).await);
    }
    s.check(loaded).await
}

/// The first call of [`transitive`], with everything that a target of heph's own drivers can have.
/// The plugin gives the def back as it received it.
pub async fn transitive_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("transitive_full")?;
    let loaded = s.load(link, &json!({"drivers": {"d": {}}}), json!({}))?;
    let d = of(&loaded, "d")?;
    let applied = apply(d, &full_def_of_heph(), &full_sandbox_of_heph()).await;
    s.got("echoed", applied);
    s.check(loaded).await
}
