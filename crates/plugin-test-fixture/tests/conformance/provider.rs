//! The provider: what it declares, what it finds, and what it asks heph.

use crate::driver::with;
use crate::functions::values;
use crate::harness::Scenario;
use crate::host::{Answers, Tar};
use crate::link::{Link, Loaded};
use anyhow::Context as _;
use hcore::hartifactcontent::tar::TarPacker;
use hcore::hasync::StdCancellationToken;
use hplugin::eresult::{ArtifactMeta, EResult};
use hplugin::provider::{
    ConfigRequest, GetError, GetRequest, GetResponse, ListPackagesRequest, ListRequest,
    NoopExecutor, ProbeRequest, Provider, ProviderExecutor,
};
use plugin_test_fixture::plain::{Plain, summed};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::Arc;

pub fn of(loaded: &Loaded) -> anyhow::Result<&dyn Provider> {
    loaded.provider.as_deref().context("the script's provider")
}

/// What the provider says of itself, through every method that says it.
pub fn declaration(p: &dyn Provider) -> anyhow::Result<Json> {
    Ok(json!({
        "name": p.config(ConfigRequest {})?.name,
        "state_schema": p.state_schema().to_plain(),
        "address_args": p.address_args(),
    }))
}

/// What a `get` of `addr` gives.
pub async fn get(
    p: &dyn Provider,
    addr: &str,
    states: &Json,
    executor: Arc<dyn ProviderExecutor>,
) -> anyhow::Result<Json> {
    let req = GetRequest {
        request_id: "r".to_owned(),
        addr: hmodel::htaddr::parse_addr(addr)?,
        states: Plain::from_plain(states)?,
        executor,
    };
    match p.get(req, &StdCancellationToken::new()).await {
        Ok(GetResponse { target_spec, meta }) => Ok(json!({
            "spec": target_spec.to_plain(),
            "meta": meta.map(|m| m.to_decl()).to_plain(),
        })),
        Err(GetError::NotFound) => Ok(json!("not found")),
        Err(GetError::Other(e)) => Err(e),
    }
}

/// The least that a plugin does: it is created with options of every kind, and
/// its provider says what it is, finds a target, finds none, fails, asks heph
/// for something, and is probed.
pub async fn slice(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("slice")?;
    let spec = json!({"addr": "//p:t@a=1", "driver": "d", "config": values(), "labels": ["l"]});
    let state = json!([{"package": "p", "provider": "o", "state": values()}]);
    let script = json!({"provider": {
        "address_args": ["a"],
        "get": {
            "//p:t@a=1": [{"reply": {"spec": spec}}],
            "//p:notes": [{"note_dep": "//p:x"}, {"note_dep": "//p:cycle"},
                          {"reply": {"spec": {"addr": "//p:notes", "driver": "d"}}}],
            "//p:broken": [{"error": {"frames": ["outer", "inner"]}}],
        },
        "probe": {"p": [{"reply": state}], "*": [{"reply": []}]},
    }});
    let options = json!({
        "text": "a", "empty": "", "yes": true, "none": null, "whole": -3, "large": u64::MAX,
        "part": 1.0, "list": [1, [], {}], "map": {"b": {"c": [null]}, "a": 1},
    });
    let loaded = s.load(link, &script, options)?;
    let p = of(&loaded)?;
    s.got("declaration", declaration(p));
    for addr in ["//p:t@a=1", "//p:notes", "//p:broken", "//p:nowhere"] {
        let executor = Arc::new(Answers {
            record: s.record.clone(),
            says: json!({"note_dep": {"//p:cycle": {"error": {"frames": ["a cycle"]}}}}),
            results: BTreeMap::new(),
        });
        s.lend("an executor", &executor);
        s.got(addr, get(p, addr, &state, executor).await);
    }
    for package in ["p", "none"] {
        let req = ProbeRequest {
            request_id: "r".to_owned(),
            package: package.into(),
        };
        let r = p.probe(req, &StdCancellationToken::new()).await;
        s.got(package, r.map(|r| r.states.to_plain()));
    }
    s.check(loaded).await
}

/// All that can be said of a target beside its spec.
fn every_meta() -> Json {
    json!({
        "doc": "Title\n\nBody.", "params": [["p", "dflt"], ["q", null]],
        "attach": [{"files": ["*.x"], "pattern": "(x)", "bind": {"q": "{symbol}"}},
                   {"files": ["f"], "line": 3}],
        "endpoints": [{"name": "e", "protocol": "http", "port": 80, "program": "//p:g"}],
        "listed_args": ["a"],
    })
}

pub async fn provider(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("provider")?;
    let spec = json!({
        "addr": "//p:t@a=1", "driver": "d", "config": values(), "labels": ["l"],
        "transitive": {
            "tools": [{"ref": {"ref": "//p:tool", "output": "o", "filters": ["f"]},
                       "group": "g", "hash": true, "id": "i"}],
            "deps": [{"ref": {"ref": "//p:dep"}, "mode": "Link", "group": "g",
                      "runtime": true, "hash": true, "id": "j"}],
            "env": {"A": {"value": {"Literal": ""}, "hash": true, "append": true,
                          "append_prefix": ":"},
                    "B": {"value": "Pass"}},
        },
        "approval": {"required": true, "notice": ["n"]},
        "source": {"file": "p/BUILD", "call": [1, 2, 3, 4],
                   "evaluated": {"content": "0123456789abcdef", "args": "Options"}},
    });
    let bare = json!({"addr": "//p:bare", "driver": "d"});
    let meta = every_meta();
    // Each part there, and empty.
    let empty = json!({"addr": "//p:empty", "driver": "d", "labels": [""], "transitive": {
        "tools": [{"ref": {"ref": "//p:tool", "output": ""}}],
        "deps": [{"ref": {"ref": "//p:dep"}, "mode": "None"}],
    }});
    // What heph checks when it reads it, so each is asked for by itself.
    let endpoint =
        |program: Json| json!({"name": "e", "protocol": "http", "port": 80, "program": program});
    let metas = [
        ("//p:nothing", json!({})),
        ("//p:listed_args", json!({"listed_args": ["a"]})),
        (
            "//p:no_doc",
            json!({"params": [["p", null]], "listed_args": [""]}),
        ),
        ("//p:empty_doc", json!({"doc": "", "params": [["p", null]]})),
        ("//p:no_param_name", json!({"params": [["", null]]})),
        ("//p:empty_default", json!({"params": [["p", ""]]})),
        ("//p:no_files", json!({"attach": [{}]})),
        ("//p:any_file", json!({"attach": [{"files": ["f"]}]})),
        (
            "//p:line_zero",
            json!({"attach": [{"files": ["f"], "line": 0}]}),
        ),
        (
            "//p:empty_pattern",
            json!({"attach": [{"files": ["f"], "pattern": ""}]}),
        ),
        (
            "//p:no_program",
            json!({"endpoints": [endpoint(json!(null))]}),
        ),
        (
            "//p:empty_program",
            json!({"endpoints": [endpoint(json!(""))]}),
        ),
        ("//p:empty_endpoint", json!({"endpoints": [{}]})),
    ];
    let state = json!([{"package": "p", "provider": "o", "state": values()}]);
    let mut gets = json!({
        "//p:t": [{"reply": {"spec": spec, "meta": meta}}],
        "//p:bare": [{"reply": {"spec": bare}}],
        "//p:empty": [{"reply": {"spec": empty}}],
        "//p:asks": [{"note_dep": "//p:x"}, {"result": "//p:x"}, {"fail_with_last": null}],
        "//p:broken": [{"error": {"frames": ["evaluating"], "typed": {"diagnostic":
            {"message": "bad name", "file": "p/BUILD", "snippet": "x = y", "hint": "z"}}}}],
    });
    for (addr, meta) in &metas {
        let answer = json!({*addr: [{"reply": {"spec": bare, "meta": meta}}]});
        gets = with(&gets, &answer);
    }
    let script = json!({"provider": {
        "state_schema": {"fields": [{"name": "s", "ty": "Int", "doc": "d", "required": true}]},
        "address_args": ["a"],
        "get": gets,
        "probe": {"p": [{"reply": state}], "broken": [{"error": {"frames": ["outer", "inner"]}}],
                  "*": [{"reply": []}]},
    }});
    let loaded = s.load(link, &script, json!({}))?;
    let p = of(&loaded)?;
    s.got("declaration", declaration(p));
    for addr in [
        "//p:t",
        "//p:bare",
        "//p:empty",
        "//p:asks",
        "//p:broken",
        "//p:nowhere",
    ]
    .into_iter()
    .chain(metas.iter().map(|(addr, _)| *addr))
    {
        let r = get(p, addr, &state, Arc::new(NoopExecutor)).await;
        s.got(addr, r);
    }
    for package in ["p", "broken", "empty"] {
        let req = ProbeRequest {
            request_id: "r".to_owned(),
            package: package.into(),
        };
        let r = p.probe(req, &StdCancellationToken::new()).await;
        s.got(package, r.map(|r| r.states.to_plain()));
    }
    s.check(loaded).await
}

/// The target of [`provider`] with every part of a spec that a target can have:
/// without a dep's `Link` and an env's `append`, which nothing sets or reads
/// outside this fixture, and which the interface does not have.
pub async fn provider_full(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("provider_full")?;
    let spec = json!({
        "addr": "//p:t@a=1", "driver": "d", "config": values(), "labels": ["l", "m"],
        "transitive": {
            "tools": [{"ref": {"ref": "//p:tool", "output": "o", "filters": ["f"]},
                       "group": "g", "hash": true, "id": "i"}],
            "deps": [{"ref": {"ref": "//p:dep", "output": "o", "filters": ["f", "g"]},
                      "mode": "None", "group": "g", "runtime": true, "hash": true, "id": "j"}],
            "env": {"A": {"value": {"Literal": ""}, "hash": true},
                    "B": {"value": "Pass"}},
        },
        "approval": {"required": true, "notice": ["n"]},
        "source": {"file": "p/BUILD", "call": [1, 2, 3, 4]},
    });
    let gets = json!({"//p:t": [{"reply": {"spec": spec, "meta": every_meta()}}]});
    let loaded = s.load(link, &json!({"provider": {"get": gets}}), json!({}))?;
    let executor = Arc::new(NoopExecutor);
    let r = get(of(&loaded)?, "//p:t", &json!([]), executor).await;
    s.got("//p:t", r);
    s.check(loaded).await
}

/// A list as heph reads it. Whether one that fails at once does so as a list, or
/// as a list whose first item fails, is the interface's, so both read the same.
fn read<T>(
    list: anyhow::Result<impl Iterator<Item = anyhow::Result<T>>>,
    plain: fn(&T) -> Json,
) -> Json {
    let (list, failed) = match list {
        Ok(list) => (Some(list), None),
        Err(e) => (None, Some(Err(e))),
    };
    let items = list.into_iter().flatten().chain(failed);
    let items = items.map(|r| match r {
        Ok(t) => plain(&t),
        Err(e) => json!({"err": plugin_test_fixture::errors::to_plain(&e)}),
    });
    summed(items.collect())
}

/// What lists hold and in what order. An interface that sends them in pages
/// must not show it: the counts are at and past 1024, a pause leaves a page
/// with nothing in it before the last, and heph stops reading one in the
/// middle.
pub async fn lists(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("lists")?;
    let many =
        |prefix: &str, n: u32| json!([{"reply": [{"many": {"prefix": prefix, "count": n}}]}]);
    let failing = json!([{"reply": ["//p:a", {"error": {"frames": ["outer", "inner"]}}, "//p:b"]}]);
    let paused = json!([{"reply": ["//p:a", {"pause": 300}, "//p:b", {"pause": 300}]}]);
    let facts = json!({"labels": ["l"], "driver": "d", "has_codegen": true,
                       "attach_hint": ["*.x"], "family": true});
    let none = json!({"labels": [], "driver": "", "has_codegen": false, "attach_hint": [],
                      "family": false});
    let script = json!({"provider": {
        "list": {
            "facts": [{"reply": [
                {"addr": "//p:every", "facts": facts}, {"addr": "//p:empty@a=1", "facts": none},
                "//p:unknown",
            ]}],
            "empty": [{"reply": []}],
            "page": many("//p:t", 1024), "page_and_one": many("//p:t", 1025),
            "pages": many("//p:t", 2500), "left": many("//p:t", 2500),
            "paused": paused,
            "fails_midway": failing,
            "fails": [{"error": {"frames": ["outer"], "typed": {"cycle": ["//a:b"]}}}],
            "panics": [{"panic": "the script says so"}],
            "asks": [{"states_under": "p"}, {"query": {"matcher": {"Package": "p"}}},
                     {"reply": ["//p:a"]}],
        },
        "list_packages": {
            "": many("p/", 1025), "none": [{"reply": []}], "one": [{"reply": ["one"]}],
            "fails_midway": [{"reply": ["a", {"error": "cannot walk"}, "b"]}],
            "fails": [{"error": "cannot start"}],
        },
    }});
    let loaded = s.load(link, &script, json!({}))?;
    let p = of(&loaded)?;
    let never = StdCancellationToken::new();
    let states = json!([{"package": "p", "provider": "o", "state": values()}]);
    for package in [
        "facts",
        "empty",
        "page",
        "page_and_one",
        "pages",
        "left",
        "paused",
        "fails_midway",
        "fails",
        "panics",
        "asks",
    ] {
        let executor = Arc::new(Answers {
            record: s.record.clone(),
            says: json!({"states_under": states, "query": {"error": "not from a list"}}),
            results: BTreeMap::new(),
        });
        s.lend("an executor", &executor);
        let req = ListRequest {
            request_id: "r".to_owned(),
            package: package.into(),
            states: if package == "facts" {
                Plain::from_plain(&states)?
            } else {
                vec![]
            },
            executor,
        };
        let r = p.list(req, &never).await;
        let r = r.map(|l| l.take(if package == "left" { 2 } else { usize::MAX }));
        let r = read(
            r,
            |r| json!({"addr": r.addr.to_plain(), "facts": r.facts.to_plain()}),
        );
        s.got(package, Ok(r));
    }
    for prefix in ["", "none", "one", "fails_midway", "fails"] {
        let req = ListPackagesRequest {
            prefix: prefix.into(),
        };
        let r = p.list_packages(req, &never).await;
        s.got(prefix, Ok(read(r, |r| r.pkg.to_plain())));
    }
    s.check(loaded).await
}

/// Every callback of a provider's call: what heph is asked, and what the plugin
/// is told, builds with their artifacts among it.
pub async fn callbacks(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("callbacks")?;
    std::os::unix::fs::symlink("run", s.path("link")).context("a symlink")?;
    let big: Vec<u8> = (0..200_000u32)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let mut files = TarPacker::new();
    files.create_raw(b"#!/bin/sh\n".to_vec(), "bin/run", true);
    files.create_file(s.path("link").to_string_lossy(), "bin/link");
    files.create_raw(Vec::new(), "empty", false);
    files.create_raw(big, "big", false);
    let mut cached = TarPacker::new();
    cached.create_raw(vec![0, 255], "bytes", false);
    let mut cached = Tar::pack(cached)?;
    let at = s.path("cached.tar");
    std::fs::write(&at, &cached.bytes).context("a cached artifact")?;
    cached.at = Some(at);
    // One whole entry, then the error, where the archive's end belongs.
    let mut half = TarPacker::new();
    half.create_raw(b"first".to_vec(), "first", false);
    half.create_raw(b"second".to_vec(), "second", false);
    let mut half = Tar::pack(half)?;
    half.bytes.truncate(1024);
    half.breaks = true;
    let built = |artifacts: Vec<Arc<Tar>>, support: Vec<Arc<Tar>>| EResult {
        artifacts_meta: artifacts
            .iter()
            .map(|_| ArtifactMeta::output("0123", "g"))
            .chain(support.iter().map(|_| ArtifactMeta::support("0123", "")))
            .collect(),
        artifacts: artifacts.into_iter().map(|a| a as _).collect(),
        support_artifacts: support.into_iter().map(|a| a as _).collect(),
    };
    // Without a byte in it, and one of the two without a hash and a size.
    let bare = |vague| Tar {
        bytes: vec![],
        at: None,
        breaks: false,
        vague,
    };
    let contents = [Tar::pack(files)?, cached, half, bare(false), bare(true)].map(Arc::new);
    for c in &contents {
        s.lend("an artifact", c);
    }
    let [streamed, on_disk, breaks, bare, vague] = contents;
    let results = BTreeMap::from([
        (
            "//p:built",
            built(vec![Arc::clone(&streamed), on_disk], vec![streamed]),
        ),
        ("//p:nothing", built(vec![], vec![])),
        ("//p:breaks", built(vec![breaks], vec![])),
        ("//p:bare", built(vec![bare, vague], vec![])),
    ]);
    let results = results
        .into_iter()
        .map(|(a, r)| (a.to_owned(), Arc::new(r)))
        .collect();

    let cycle = json!({"error": {"frames": ["outer"], "typed": {"cycle": ["//p:t", "//p:x"]}}});
    let cancelled = json!({"error": {"frames": ["outer"], "typed": {"cancelled": null}}});
    let failed = json!({"error": {"frames": ["outer", "inner"]}});
    let errors = json!({"//p:cycle": cycle, "//p:cancelled": cancelled, "//p:failed": failed});
    let states = json!([{"package": "p", "provider": "o", "state": values()},
                        {"package": "p/q", "provider": "o", "state": {}}]);
    let matcher = json!({"Or": [
        {"Addr": "//p:t@a=1"}, {"Label": "l"}, {"Driver": "d"}, {"TreeOutputTo": "p"},
        {"And": [{"Package": "p"}, {"Not": {"PackagePrefix": "p/q"}}]},
    ]});
    let mut steps = vec![];
    for op in ["note_dep", "result"] {
        for addr in [
            "//p:built",
            "//p:nothing",
            "//p:cycle",
            "//p:cancelled",
            "//p:failed",
        ] {
            steps.push(json!({op: addr}));
        }
    }
    steps.extend([
        json!({"result": "//p:breaks"}),
        json!({"result": "//p:bare"}),
        json!({"query": {"matcher": matcher, "extra_skip": ["o", "fixture"]}}),
        json!({"states_under": "p"}),
        json!({"states_under": ""}),
        json!({"states_at": "p"}),
    ]);
    let ends = |step: &str, body: Json| json!([{step: body}, {"fail_with_last": null}]);
    let asks = json!({"query": {"matcher": {"Package": ""}}});
    let script = json!({"provider": {"get": {
        "//p:all": steps,
        "//p:empty": [asks, {"states_under": "p"}, {"states_at": "p"}],
        "//p:failing": [asks, {"states_under": "p"}, {"states_at": "p"}],
        "//p:cycles": ends("result", json!("//p:cycle")),
        "//p:notes_a_cycle": ends("note_dep", json!("//p:cycle")),
        "//p:is_cancelled": ends("result", json!("//p:cancelled")),
        "//p:fails": ends("result", json!("//p:failed")),
    }}});
    let loaded = s.load(link, &script, json!({}))?;
    let p = of(&loaded)?;
    let ok = json!({"note_dep": errors, "result": errors, "query": ["//p:a", "//p:b@x=1"],
                    "states_under": states, "states_at": states});
    let fail = json!({"query": cycle, "states_under": failed, "states_at": cancelled});
    let results: BTreeMap<String, Arc<EResult>> = results;
    for (addr, says) in [
        ("//p:all", &ok),
        ("//p:empty", &json!({})),
        ("//p:failing", &fail),
        ("//p:cycles", &ok),
        ("//p:notes_a_cycle", &ok),
        ("//p:is_cancelled", &ok),
        ("//p:fails", &ok),
    ] {
        let executor = Arc::new(Answers {
            record: s.record.clone(),
            says: says.clone(),
            results: results.clone(),
        });
        s.lend("an executor", &executor);
        let r = get(p, addr, &json!([]), executor).await;
        s.got(addr, r);
    }
    drop(results);
    s.check(loaded).await
}
