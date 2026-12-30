//! Cache backends: what each declares, how one is opened, the six calls on a
//! cache, and the one thing a backend asks heph for, its credential's material.
//! No call takes a cancellation token: heph drops the call. Every secret here
//! is made up and says so.

use crate::driver::with;
use crate::ending::until;
use crate::harness::{Record, Scenario};
use crate::link::{Link, Loaded};
use crate::presenter::material;
use crate::runner;
use crate::secrets::{SECRET, apart};
use anyhow::Context as _;
use hplugin::cache_backend::{BackendContext, CacheBackend, CacheBackendFactory, Opened};
use hplugin::credential::Material;
use plugin_test_fixture::plain::{Plain, field, object, summed};
use plugin_test_fixture::script::{DROPPED, FAILS, GATE};
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;

/// The backends of a script. Each says what its stores are called, or heph
/// refuses it; one that does not get to say anything stays as it is.
pub fn backends_of(mut backends: Json) -> Json {
    for (_, backend) in backends.as_object_mut().into_iter().flatten() {
        let says = backend.get("declaration").cloned().unwrap_or(json!({}));
        if !says.is_array() {
            let says = with(&json!({"kind_label": "a store"}), &says);
            *backend = with(backend, &json!({"declaration": says}));
        }
    }
    json!({"backends": backends})
}

/// A key with every character that one can have.
const KEY: &str = "a/K.e_y-@=,/0";

/// A material in full. Where heph got it from is heph's own to know, and does
/// not cross.
fn whole_material() -> Json {
    with(
        &material(),
        &json!({"env_digest": null, "expiry_note": null}),
    )
}

/// What heph opens a cache with that has nothing to say: one call at a time is
/// the least there can be.
pub fn nothing() -> Json {
    json!({"concurrency": 1})
}

/// What a backend answers `open` with.
fn opens(remedy: &str) -> Json {
    json!({"reply": {"remedy": remedy}})
}

/// The script's backend `name`.
fn backend<'a>(loaded: &'a Loaded, name: &str) -> anyhow::Result<&'a dyn CacheBackendFactory> {
    let found = loaded.cache_backends.iter().find(|b| b.name() == name);
    Ok(&**found.with_context(|| format!("the script's backend {name}"))?)
}

/// heph's side of an open cache: it records that it is asked for the material,
/// and answers with `says`: the material, `{"error": …}` or `"never"`.
pub struct Keeper {
    record: Record,
    of: String,
    says: Json,
    /// Told when a question that is never answered is asked.
    asked: Notify,
    /// Told when that question is let go.
    let_go: Notify,
}

/// Tells of the end of what holds it.
struct Tells<'a>(&'a Notify);

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait::async_trait]
impl BackendContext for Keeper {
    async fn material(&self) -> anyhow::Result<Material> {
        self.record
            .push(json!({"asked": "material", "of": self.of}));
        if self.says == "never" {
            let _tells = Tells(&self.let_go);
            self.asked.notify_one();
            std::future::pending::<()>().await;
        }
        match self.says.get("error") {
            Some(e) => Err(self.record.fails("material", e)),
            None => Plain::from_plain(&self.says),
        }
    }
}

/// heph's side of a cache, which nothing may hold once the plugin is closed.
pub fn keeper(s: &mut Scenario, of: &str, says: Json) -> Arc<Keeper> {
    let keeper = Arc::new(Keeper {
        record: s.record.clone(),
        of: of.to_owned(),
        says,
        asked: Notify::new(),
        let_go: Notify::new(),
    });
    s.lend(&format!("the context of {of}"), &keeper);
    keeper
}

/// Opens a cache of the script's backend `name`.
pub async fn open(
    loaded: &Loaded,
    name: &str,
    ctx: Arc<Keeper>,
    req: &Json,
) -> anyhow::Result<Opened> {
    backend(loaded, name)?
        .open(ctx, Plain::from_plain(req)?)
        .await
}

/// Opens a cache whose backend has nothing to ask.
async fn opened(
    s: &mut Scenario,
    loaded: &Loaded,
    name: &str,
) -> anyhow::Result<Arc<dyn CacheBackend>> {
    let ctx = keeper(s, name, Json::Null);
    Ok(open(loaded, name, ctx, &nothing()).await?.backend)
}

/// heph lets go of a `cache` of the script's backend `name`, and this waits until the plugin has closed
/// it, as heph does not: the journal has the close after what the cache was last asked, and before what
/// comes next.
pub async fn closes(s: &Scenario, name: &str, cache: Arc<dyn CacheBackend>) -> anyhow::Result<()> {
    let from = s.here()?;
    drop(cache);
    s.says_at(&format!("backend.close {name}"), from).await
}

/// What heph has of a cache it opened.
fn remedy(opened: &Opened) -> Json {
    json!({"remedy": opened.remedy.to_plain()})
}

/// Every call on an open cache.
pub const CALLS: [&str; 6] = [
    "get_to_file",
    "put_from_file",
    "read_small",
    "write_small",
    "exists",
    "list_names",
];

/// `steps` for every call.
fn all(steps: impl Fn(&str) -> Json) -> Json {
    let calls = CALLS.map(|op| (op.to_owned(), steps(op)));
    Json::Object(calls.into_iter().collect())
}

/// Makes call `op` with what it takes `of` a `key`, a `path` and `bytes`.
pub async fn ask(cache: &dyn CacheBackend, op: &str, of: &Json) -> anyhow::Result<Json> {
    let o = object(of, op, &["key", "path", "bytes"])?;
    let (key, path): (String, PathBuf) = (field(o, "key")?, field(o, "path")?);
    Ok(match op {
        "get_to_file" => cache.get_to_file(&key, &path).await?.to_plain(),
        "put_from_file" => cache
            .put_from_file(&key, &path)
            .await
            .map(|()| Json::Null)?,
        "read_small" => cache.read_small(&key).await?.to_plain(),
        "write_small" => {
            let bytes: Vec<u8> = field(o, "bytes")?;
            cache.write_small(&key, &bytes).await?;
            Json::Null
        }
        "exists" => json!(cache.exists(&key).await?),
        "list_names" => {
            let names = cache.list_names(&key).await?;
            summed(names.iter().map(Plain::to_plain).collect())
        }
        other => anyhow::bail!("a cache has no call {other}"),
    })
}

/// A key, bytes, and a file: the object to put, or where one is to go.
pub fn given(s: &Scenario, op: &str) -> Json {
    let file = if op == "put_from_file" { "src" } else { "dest" };
    json!({"key": KEY,"path": s.path(file), "bytes": "hex:ff00"})
}

/// The object heph finds where it wanted one, and takes away.
fn arrived(s: &Scenario, dest: &Path) {
    let holds = std::fs::read(dest).ok();
    s.record
        .push(json!({"of": "dest", "holds": holds.to_plain()}));
    // There may be none.
    drop(std::fs::remove_file(dest));
}

/// Makes call `op` and records its outcome, and the file it leaves.
async fn asks(s: &Scenario, cache: &dyn CacheBackend, name: &str, op: &str) {
    let got = ask(cache, op, &given(s, op)).await;
    s.got(&format!("{op} {name}"), got);
    if op == "get_to_file" {
        arrived(s, &s.path("dest"));
    }
}

/// Every kind of failure, and the two a backend has of its own.
fn failures() -> anyhow::Result<Vec<(String, Json)>> {
    let own = json!({
        "//p:auth": [{"error": {"frames": ["outer"], "typed": {"auth": {"frames": ["in", "ner"]}}}}],
        "//p:skip": [{"error": {"frames": ["outer"], "typed": {"skip": "inner"}}}],
        "//p:skip_bare": [{"error": {"frames": [], "typed": {"skip": {"frames": [], "typed": {"cancelled": null}}}}}],
    });
    let failures = with(&runner::failures(), &own);
    let failures = failures.as_object().context("the failures")?;
    Ok(failures
        .iter()
        .map(|(addr, steps)| (addr.replace("//p:", ""), steps.clone()))
        .collect())
}

/// The error the only step of `steps` fails with.
fn error(steps: &Json) -> Json {
    steps[0].clone()
}

/// What a script answers call `op` with, every part of it there.
fn full_answer(op: &str) -> Json {
    match op {
        "get_to_file" => json!([{"write": "hex:ff00"}, {"reply": 2}]),
        "put_from_file" => json!([{"read": null}]),
        "read_small" => json!([{"reply": "hex:ff00"}]),
        "exists" => json!([{"reply": true}]),
        "list_names" => json!([{"reply": ["b", "a", "b", "", "é/x\n"]}]),
        _ => json!([]),
    }
}

/// What a script answers call `op` with, where the object is there and empty.
fn empty_answer(op: &str) -> Json {
    match op {
        "get_to_file" => json!([{"write": ""}, {"reply": 0}]),
        "read_small" => json!([{"reply": ""}]),
        "exists" => json!([{"reply": false}]),
        "list_names" => json!([{"reply": []}]),
        _ => json!([]),
    }
}

/// Every part of a declaration there. `env_namespace` does not cross: heph reads
/// nothing of it.
fn full_declaration() -> Json {
    json!({
        "schemes": ["blob", "blobs"], "accepts": ["token", "basic"], "env_namespace": "",
        "kind_label": "a blob store",
        "https_hosts": [
            {"suffix": "blobs.example", "rewrites": [
                {"host": "{b}.*.blobs.example", "uri": "blob://{b}/{path}", "options": {"region": "r", "e": ""}},
                {"host": "", "uri": "", "options": {}},
            ]},
            {"suffix": "other.example", "rewrites": []},
        ],
    })
}

/// Every part of opening a cache there. More than `u32::MAX` calls at once are
/// not told apart, and of a name that is there twice the first counts.
fn full_request() -> Json {
    json!({
        "uri": "blob://bucket/p é?x=1", "concurrency": u64::MAX,
        "options": {"k": "v", "empty": ""}, "cache_env_prefix": "HEPH_CACHE_X_",
        "env": [["K", "v é"], ["K", "again"], ["EMPTY", ""]], "credentialed": true,
    })
}

/// The declaration, `open` and every call: in full, with each part empty, and
/// with nothing; every kind of failure; a panic in each.
pub async fn backends(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("backends")?;
    let panics = json!([{"panic": "the script says so"}]);
    // One that panics as it declares itself, which is while heph loads it.
    let script = json!({"backends": {"b": {"declaration": panics}}});
    s.got("load", s.load(link, &script, json!({})).map(|_| Json::Null));
    let script = json!({"backends": {"b": {}}});
    let unnamed = s.load(link, &script, json!({})).map(|_| Json::Null);
    let unnamed = unnamed.map_err(|e| {
        // Up to there it has the library's path.
        let why = e.root_cause().to_string();
        let said = why.split_once(") is ").map(|(_, said)| said.to_owned());
        anyhow::anyhow!(said.unwrap_or(why))
    });
    s.got("load a store that is called nothing", unnamed);

    let mut backends = Map::new();
    let mut add = |name: &str, calls: &Json, more: Json| {
        backends.insert(name.to_owned(), with(calls, &more));
    };
    let full = json!({"declaration": full_declaration(), "open": [opens("log in é")]});
    add("full", &all(full_answer), full);
    let empty = json!({
        "declaration": {"schemes": [""], "https_hosts": [{"suffix": "", "rewrites": []}]},
        "open": [opens("")],
    });
    add("empty", &all(empty_answer), empty);
    add("says_nothing", &json!({}), json!({}));
    let names: Vec<String> = (0..10_000).map(|n| format!("name {n}")).collect();
    // What a file does is in `backend_files`.
    let long = json!({
        "get_to_file": [{"reply": null}], "put_from_file": [], "write_small": [], "exists": [],
        "read_small": [{"reply": {"repeat": "é", "times": 2_500_000}}],
        "list_names": [{"reply": names}],
    });
    add("long", &long, json!({}));
    add("panics", &all(|_| panics.clone()), json!({}));
    add("open_panics", &json!({}), json!({"open": panics}));
    add("close_panics", &json!({}), json!({"close": panics}));
    let failures = failures()?;
    for (name, steps) in &failures {
        add(name, &all(|_| steps.clone()), json!({}));
        add(&format!("open_{name}"), &json!({}), json!({"open": steps}));
    }
    let loaded = s.load(link, &backends_of(Json::Object(backends)), json!({}))?;
    for name in ["full", "empty", "says_nothing"] {
        let decl = backend(&loaded, name)?.declaration().to_plain();
        s.got(&format!("declaration {name}"), Ok(decl));
    }

    std::fs::write(s.path("src"), [0xff, 0]).context("the object to put")?;
    let empty = with(&nothing(), &json!({"options": {}, "env": [["", ""]]}));
    for (name, req) in [
        ("full", &full_request()),
        ("empty", &empty),
        ("says_nothing", &nothing()),
    ] {
        let ctx = keeper(&mut s, name, Json::Null);
        let cache = open(&loaded, name, ctx, req).await?;
        s.got(&format!("open {name}"), Ok(remedy(&cache)));
        for op in CALLS {
            asks(&s, &*cache.backend, name, op).await;
        }
        closes(&s, name, cache.backend).await?;
    }

    let cache = opened(&mut s, &loaded, "long").await?;
    let x = |times: usize| json!({"repeat": "x", "times": times});
    // No part of a key is longer.
    let long = json!({"key": x(255), "path": s.path("dest"), "bytes": x(5_000_000)});
    for op in CALLS {
        let got = ask(&*cache, op, &long).await;
        s.got(&format!("{op} long"), got);
    }
    // None of these is a key, and the plugin hears of none.
    for (what, key) in [
        ("no key", json!("")),
        ("an odd key", json!("a/key é\n")),
        ("too long", x(256)),
    ] {
        for op in CALLS {
            let of = with(&given(&s, op), &json!({"key": key}));
            s.got(&format!("{op} {what}"), ask(&*cache, op, &of).await);
        }
    }
    closes(&s, "long", cache).await?;

    for (name, _) in &failures {
        let failing = format!("open_{name}");
        let ctx = keeper(&mut s, &failing, Json::Null);
        let got = open(&loaded, &failing, ctx, &full_request()).await;
        s.got(&failing, got.map(|o| remedy(&o)));
        let cache = opened(&mut s, &loaded, name).await?;
        // The others say the same whatever the call.
        let every = ["fails", "auth", "skip"].contains(&name.as_str());
        for op in CALLS.into_iter().filter(|op| every || *op == "exists") {
            asks(&s, &*cache, name, op).await;
        }
        closes(&s, name, cache).await?;
    }

    let ctx = keeper(&mut s, "open_panics", Json::Null);
    let got = open(&loaded, "open_panics", ctx, &full_request()).await;
    s.got("open_panics", got.map(|o| remedy(&o)));
    let cache = opened(&mut s, &loaded, "panics").await?;
    for op in CALLS {
        asks(&s, &*cache, "panics", op).await;
    }
    closes(&s, "panics", cache).await?;
    // heph is told of none of it: a close has no outcome.
    for _ in 0..2 {
        let cache = opened(&mut s, &loaded, "close_panics").await?;
        let from = s.here()?;
        closes(&s, "close_panics", cache).await?;
        s.says(FAILS, from).await?;
    }
    let after = opened(&mut s, &loaded, "full").await?;
    asks(&s, &*after, "after", "exists").await;
    closes(&s, "full", after).await?;
    s.check(loaded).await
}

/// The object's file, as heph names it and as the backend leaves it.
pub async fn backend_files(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("backend_files")?;
    let last = json!({"fail_with_last": null});
    let part = json!({"write": "part of it"});
    let script = backends_of(json!({
        "works": {"get_to_file": [{"write": "all of it"}, last], "put_from_file": [{"read": null}, last]},
        "fails": {"get_to_file": [part, {"error": "the script says so"}]},
        "panics": {"get_to_file": [part, {"panic": "the script says so"}]},
        "wrote_none": {"get_to_file": [part]},
        "wrote_less": {"get_to_file": [part, {"reply": 1_000}]},
        "wrote_nothing": {"get_to_file": [{"reply": 3}]},
        "long": {
            "get_to_file": [{"write": {"repeat": "x", "times": 5_000_000}}, {"reply": 5_000_000}],
            "put_from_file": [{"read": null}],
        },
    }));
    let loaded = s.load(link, &script, json!({}))?;
    std::fs::write(s.path("long"), "x".repeat(5_000_000)).context("the object to put")?;

    let works = opened(&mut s, &loaded, "works").await?;
    // The scenario's directory has a directory `root` and nothing `missing`. The
    // last is a path that is not UTF-8.
    let paths = [
        ("missing", s.path("missing/file")),
        ("a directory", s.path("root")),
        ("not UTF-8", Plain::from_plain(&json!("hex:2fff"))?),
    ];
    for (what, path) in paths {
        for op in ["get_to_file", "put_from_file"] {
            let of = json!({"key": "k", "path": path.to_plain()});
            s.got(&format!("{op} {what}"), ask(&*works, op, &of).await);
        }
    }
    for name in [
        "fails",
        "panics",
        "wrote_none",
        "wrote_less",
        "wrote_nothing",
        "long",
    ] {
        let cache = opened(&mut s, &loaded, name).await?;
        asks(&s, &*cache, name, "get_to_file").await;
        closes(&s, name, cache).await?;
    }
    let long = opened(&mut s, &loaded, "long").await?;
    let of = json!({"key": "k", "path": s.path("long")});
    s.got(
        "put_from_file long",
        ask(&*long, "put_from_file", &of).await,
    );
    closes(&s, "works", works).await?;
    closes(&s, "long", long).await?;
    s.check(loaded).await
}

/// A backend asks heph for its credential's material: as it opens and in every
/// call, answered and refused in every way. Two caches of one backend ask each
/// for its own, also while the other is at work.
pub async fn backend_material(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("backend_material")?;
    let nothing = nothing();
    let asked = json!({"material": null});
    let and_fails = json!([asked, {"fail_with_last": null}]);
    let gated = json!([{"gate": "one"}, asked, {"reply": true}]);
    let and_goes_on = json!({"open": [asked, asked, opens("goes on")], "exists": gated});
    let script = backends_of(json!({
        "goes_on": with(&all(|_| json!([asked])), &and_goes_on),
        "fails": all(|_| and_fails.clone()),
        "open_fails": {"open": and_fails},
    }));
    let loaded = s.load(link, &script, json!({}))?;
    let failures = failures()?;

    let answers = [
        ("material", whole_material()),
        ("nothing", json!({})),
        ("an error", json!({"error": "the material is late"})),
    ];
    let mut caches = Vec::new();
    for (what, answer) in answers {
        let ctx = keeper(&mut s, what, answer);
        let cache = open(&loaded, "goes_on", ctx, &nothing).await?;
        s.got(&format!("open with {what}"), Ok(remedy(&cache)));
        for op in CALLS.into_iter().filter(|op| *op != "exists") {
            asks(&s, &*cache.backend, what, op).await;
        }
        caches.push(cache.backend);
    }
    // The first is held in a call while the second answers another, and ends.
    let (Some(second), Some(first)) = (caches.pop(), caches.first()) else {
        anyhow::bail!("three caches are open");
    };
    let from = s.here()?;
    let meanwhile = async {
        s.says(GATE, from).await?;
        asks(&s, &*second, "meanwhile", "read_small").await;
        closes(&s, "goes_on", second).await?;
        s.open("one")
    };
    let of = given(&s, "exists");
    let (held, done) = tokio::join!(ask(&**first, "exists", &of), meanwhile);
    done?;
    s.got("exists held", held);
    for cache in caches {
        closes(&s, "goes_on", cache).await?;
    }

    for (name, steps) in &failures {
        let answer = error(steps);
        let ctx = keeper(&mut s, name, answer.clone());
        let got = open(&loaded, "open_fails", ctx, &nothing).await;
        s.got(&format!("open {name}"), got.map(|o| remedy(&o)));
        let ctx = keeper(&mut s, name, answer);
        let cache = open(&loaded, "fails", ctx, &nothing).await?.backend;
        // The others say the same whatever the call.
        let every = ["fails", "auth", "skip"].contains(&name.as_str());
        for op in CALLS.into_iter().filter(|op| every || *op == "exists") {
            asks(&s, &*cache, name, op).await;
        }
        closes(&s, "fails", cache).await?;
    }
    s.check(loaded).await
}

/// A call that heph drops, at a gate and while heph is being asked: the plugin
/// stops too, and answers the next. An open let go leaves no cache.
pub async fn backends_let_go(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("backends_let_go")?;
    let nothing = nothing();
    let waits = json!([{"gate": "never"}]);
    let asked = json!([{"material": null}, {"gate": "never"}]);
    let part = json!({"get_to_file": [{"write": "part of it"}, {"gate": "never"}]});
    let script = backends_of(json!({
        "open_waits": {"open": waits},
        "open_asks": {"open": asked},
        "waits": with(&all(|_| waits.clone()), &part),
        "asks": all(|_| asked.clone()),
        "answers": all(full_answer),
    }));
    let loaded = s.load(link, &script, json!({}))?;
    std::fs::write(s.path("src"), "x").context("the object to put")?;
    let answers = opened(&mut s, &loaded, "answers").await?;

    let from = s.here()?;
    let ctx = keeper(&mut s, "open_waits", Json::Null);
    let call = open(&loaded, "open_waits", ctx, &nothing);
    until(call, s.says(GATE, from)).await?;
    s.says_at("backend.close open_waits", from).await?;
    let from = s.here()?;
    let ctx = keeper(&mut s, "open_asks", json!("never"));
    let call = open(&loaded, "open_asks", Arc::clone(&ctx), &nothing);
    until(call, asked_of(&ctx)).await?;
    ctx.let_go.notified().await;
    s.says_at("backend.close open_asks", from).await?;
    drop(ctx);

    let waits = opened(&mut s, &loaded, "waits").await?;
    let ctx = keeper(&mut s, "asks", json!("never"));
    let asking = open(&loaded, "asks", Arc::clone(&ctx), &nothing)
        .await?
        .backend;
    for op in CALLS {
        let of = given(&s, op);
        let from = s.here()?;
        until(ask(&*waits, op, &of), s.says(GATE, from)).await?;
        s.says(DROPPED, from).await?;
        if op == "get_to_file" {
            arrived(&s, &s.path("dest"));
        }
        let from = s.here()?;
        until(ask(&*asking, op, &of), asked_of(&ctx)).await?;
        ctx.let_go.notified().await;
        s.says(DROPPED, from).await?;
        asks(&s, &*answers, "after", op).await;
    }
    for (name, cache) in [("waits", waits), ("asks", asking), ("answers", answers)] {
        closes(&s, name, cache).await?;
    }
    drop(ctx);
    s.check(loaded).await
}

/// Once heph is asked, and does not answer.
async fn asked_of(ctx: &Keeper) -> anyhow::Result<()> {
    ctx.asked.notified().await;
    Ok(())
}

/// Every call that carries a secret, answered, failing and panicking. heph
/// itself quotes the address of a cache that does not open, with whatever is in
/// it; the interface puts no other secret in an error or a log line of its own
/// accord. Where the plugin or heph's answer writes one, it arrives.
///
/// In a process of its own, whose log and terminal nothing else writes to.
pub async fn backend_secrets(link: &dyn Link) -> anyhow::Result<()> {
    let scenario = "backend_secrets";
    let Some(log) = apart(link, scenario).await? else {
        return Ok(());
    };
    let mut s = Scenario::new(scenario)?;
    let quotes = format!("the script quotes a {SECRET}");
    let asked = json!({"material": null});
    let ways = [
        ("answers", json!([])),
        (
            "fails",
            json!([asked, {"error": {"frames": ["outer", "inner"]}}]),
        ),
        (
            "auth",
            json!([asked, {"error": {"typed": {"auth": "inner"}}}]),
        ),
        ("panics", json!([asked, {"panic": "the script says so"}])),
        ("quotes", json!([{"error": quotes}])),
        ("panics_quoting", json!([{"panic": quotes}])),
        (
            "logs",
            json!([{"log": {"level": "error", "message": quotes}}, {"error": "it logged"}]),
        ),
        ("heph_quotes", json!([asked, {"fail_with_last": null}])),
    ];
    let mut backends = Map::new();
    for (way, steps) in &ways {
        backends.insert((*way).to_owned(), all(|_| steps.clone()));
        backends.insert(format!("open_{way}"), json!({"open": steps}));
    }
    let loaded = s.load(link, &backends_of(Json::Object(backends)), json!({}))?;

    let secret_in = |uri: &str| {
        let holds = json!({
            "uri": uri, "options": {"password": SECRET}, "env": [["TOKEN", SECRET]],
            "credentialed": true,
        });
        with(&nothing(), &holds)
    };
    let (plain, holding) = (
        secret_in("blob://bucket/p"),
        secret_in(&format!("blob://user:{SECRET}@bucket/p?sig={SECRET}")),
    );
    let of = json!({"key": format!("k/{SECRET}"), "bytes": SECRET, "path": s.path("none")});
    for (way, _) in ways {
        let answer = match way {
            "heph_quotes" => json!({"error": quotes}),
            _ => whole_material(),
        };
        for (what, req) in [("", &plain), (", a secret in its address", &holding)] {
            let ctx = keeper(&mut s, way, answer.clone());
            let opens = format!("open_{way}");
            let got = match open(&loaded, &opens, ctx, req).await {
                Ok(opened) => {
                    let got = remedy(&opened);
                    closes(&s, &opens, opened.backend).await?;
                    Ok(got)
                }
                Err(why) => Err(why),
            };
            log.ended(&s.record, format!("open {way}{what}"), got);
        }
        let ctx = keeper(&mut s, way, answer);
        let cache = open(&loaded, way, ctx, &holding).await?.backend;
        for op in CALLS {
            log.ended(
                &s.record,
                format!("{op} {way}"),
                ask(&*cache, op, &of).await,
            );
        }
        closes(&s, way, cache).await?;
        let nothing = Ok(Json::Null);
        log.ended(&s.record, format!("close {way}"), nothing);
    }
    // heph cannot say this one: the path is not UTF-8.
    let ctx = keeper(&mut s, "answers", Json::Null);
    let cache = open(&loaded, "answers", ctx, &holding).await?.backend;
    let odd = json!({"key": SECRET, "path": "hex:2fff"});
    for op in ["get_to_file", "put_from_file"] {
        log.ended(
            &s.record,
            format!("{op} unsaid"),
            ask(&*cache, op, &odd).await,
        );
    }
    closes(&s, "answers", cache).await?;
    s.check(loaded).await
}
