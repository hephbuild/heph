//! Many features that heph and the plugins do not both have, at once: all that the plugins provide, all
//! that heph provides, and all that a component can do besides. One workspace uses every kind of
//! component. What needs none of the features is built as with all of them, and the rest is refused.

use super::engine::{built_in, made, target};
use super::features_off::{Built, REFUSED, built, lacking, noted, uses};
use super::*;
use hengine::engine::{MissingBackend, RemoteCacheDef};
use hplugin::provider::TargetSpec;
use hplugin_exec::pluginexec;
use plugin_abi::feature::{Class, Feature, Side};
use plugin_abi::protocol::features as f;
use serde_json::{Value as Json, json};
use std::sync::atomic::Ordering;

const PLUGINS: [&str; 7] = [
    "makes",
    "fixture",
    "runs_elsewhere",
    "acts",
    "signs_in",
    "open_caches",
    "hooks",
];

fn value(json: &Json) -> Value {
    match json {
        Json::Object(entries) => {
            let entries = entries.iter().map(|(k, v)| (k.clone(), value(v)));
            Value::Map(entries.collect())
        }
        Json::Array(all) => Value::List(all.iter().map(value).collect()),
        Json::String(text) => Value::String(text.clone()),
        Json::Bool(is) => Value::Bool(*is),
        // No target here has one of the others.
        Json::Null | Json::Number(_) => Value::Null(),
    }
}

/// A target of a driver of heph's own.
fn heph(addr: &str, driver: &str, options: &Json) -> TargetSpec {
    let options = options.as_object().expect("a map").iter();
    TargetSpec {
        driver: driver.to_owned(),
        config: options.map(|(k, v)| (k.clone(), value(v))).collect(),
        ..target(addr, &[])
    }
}

/// The targets, each of which notes in `ran` that it runs.
fn targets(ran: &str) -> Vec<TargetSpec> {
    let runner = json!({"version": 1, "fingerprint": "f", "runner": "elsewhere",
                        "config": {"do": "wraps", "route": "direct"}});
    let bash = |name: &str, says: &str, more: Json| {
        let run = format!("printf '{name} ' >> '{ran}'; printf '%s' {says} > $OUT");
        let mut options = json!({"run": run, "out": name});
        let all = options.as_object_mut().expect("a map");
        all.extend(more.as_object().expect("a map").clone());
        heph(&format!("//a:{name}"), "bash", &options)
    };
    let credential = |name: &str, present: Json| {
        let source = json!([{"kind": "signs_in.does", "config": {"fields": {"token": "t"}}}]);
        let options = json!({"sources": source, "present": present});
        heph(name, "auth.credential", &options)
    };
    let makes = |addr, options: &[(&str, &str)]| {
        let file = [("file", ran)];
        target(addr, &[options, &file[..]].concat())
    };
    vec![
        bash("own", "own", json!({})),
        bash("runner.json", &format!("'{runner}'"), json!({})),
        bash(
            "in_runner",
            "\"in $MARK\"",
            json!({"runner": "//a:runner.json"}),
        ),
        credential("//auth:helper", json!({"helper": {"presenter": "acts"}})),
        bash(
            "shown",
            "\"${TOKEN:+a credential}\"",
            json!({"credentials": ["//auth:helper"]}),
        ),
        makes("//a:asked", &[("says", "an artifact")]),
        makes(
            "//a:made",
            &[("says", "made of "), ("needs", "//a:own //a:asked")],
        ),
    ]
}

/// What the workspace has, but for what no caller asks for.
const TARGETS: [&str; 6] = [
    "//a:own",
    "//a:in_runner",
    "//a:shown",
    "//a:made",
    // The provider of a plugin has it, and is told of `//a:asked` for that.
    "//a:reads_quietly",
    "//a:runner.json",
];

/// The workspace by a heph whose cache is in `home` and whose remote cache is in a plugin. The files
/// of the notes are in `notes`, wherever the heph is.
fn workspace(home: &Path, notes: &Path, heard: &Path, off: &[&Feature]) -> Arc<Engine> {
    let uri = format!("toy://whole-whole/{}", notes.display());
    let remote = RemoteCacheDef {
        name: "shared".to_owned(),
        uri,
        read: true,
        write: true,
        concurrency: 4,
        endpoint: None,
        region: None,
        credential: None,
    };
    let engine = || {
        let config = Config {
            remote_caches: vec![remote.clone()],
            ..Config::for_tests(home)
        };
        let ran = notes.join("ran");
        let targets = targets(ran.to_str().expect("a path"));
        let mut plugins = PLUGINS.to_vec();
        // It is refused as a whole: `what_needs_a_feature_is_refused`.
        plugins.retain(|name| *name != "fixture" || !off.contains(&&f::PROVIDER));
        let mut engine = lacking(off, |without| {
            built_in(
                config,
                [&notes.join("ran"), heard],
                targets,
                &plugins,
                Vec::new(),
                without,
            )
        });
        let bash = |_: &PluginInit| -> Box<dyn hdriver_support::driver_managed::ManagedDriver> {
            Box::new(pluginexec::Driver::new_bash())
        };
        engine.register_managed_driver(bash).expect("the driver");
        engine
    };
    // Its hook panics without it.
    std::fs::write(heard, "").expect("a file");
    let mut it = engine();
    let backends = it.finish_remote_caches(MissingBackend::Fail);
    if off.contains(&&f::CACHE_BACKEND) {
        let why = format!("{:#}", backends.expect_err("nobody has the scheme"));
        assert!(
            why.contains(&without("open_caches", &f::CACHE_BACKEND)),
            "{why}"
        );
        // For a command that can do without.
        it = engine();
        let backends = it.finish_remote_caches(MissingBackend::Skip);
        backends.expect("it is left out");
    } else {
        backends.expect("the plugin has the scheme");
    }
    let it = Arc::new(it);
    it.install_exec_runner_host();
    it
}

/// What whoever names a component of the plugin is told where it is loaded without the `kind`.
fn without(plugin: &str, kind: &Feature) -> String {
    let kinds = match kind.name {
        "credential_presenter" => "presenters".to_owned(),
        "credential_source" => "sources".to_owned(),
        name => format!("{}s", name.replace('_', " ")),
    };
    format!(
        "plugin `{plugin}` is loaded without its {kinds}: the plugin was built without `{}`: {}; \
         install a newer release of the plugin",
        kind.name, kind.effect
    )
}

/// The runs that `ran` has since this was asked last, in no order.
fn runs(notes: &Path) -> Vec<String> {
    let (runs, _) = noted(&notes.join("ran"));
    let mut runs: Vec<_> = runs.split_whitespace().map(str::to_owned).collect();
    runs.sort_unstable();
    runs
}

/// Each target that is not in `refused`, by a heph with `off`, and the runs that it takes.
async fn all(
    engine: &Arc<Engine>,
    notes: &Path,
    refused: &[(&str, String)],
) -> (Vec<(&'static str, Built)>, Vec<String>) {
    let mut all = Vec::new();
    for addr in TARGETS {
        if !refused.iter().any(|(refused, _)| *refused == addr) {
            all.push((addr, built(engine.clone(), addr).await));
        }
    }
    (all, runs(notes))
}

fn text_of(file: &Path) -> String {
    std::fs::read_to_string(file).expect("a file")
}

/// Waits until each hook that a [`workspace`] without `off` has made is gone, which it writes last. The
/// file has to be there until then.
async fn gone(heard: &Path, off: &[&Feature]) {
    let hooks = 1 + usize::from(off.contains(&&f::CACHE_BACKEND));
    let gone = async {
        while text_of(heard).matches("gone\n").count() < hooks {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let gone = tokio::time::timeout(LONG, gone).await;
    assert!(gone.is_ok(), "{hooks} hooks: {}", text_of(heard));
}

/// Builds `addr`, and waits until heph has written that to its remote caches.
async fn written(engine: &Arc<Engine>, addr: &str) {
    let addr = parse_addr(addr).expect("an address");
    let state = engine.new_state();
    let writes = state.bg_pending();
    let all = ResultOptions::default();
    let engine = engine.clone();
    let result = engine.result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    result.await.expect("a build");
    let written = async {
        while writes.load(Ordering::Acquire) > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let written = tokio::time::timeout(LONG, written).await;
    written.expect("its writes to the remote cache end");
}

/// Without `off`, those of the targets that are in `refused` do not run, each with its text. All others
/// are the same to their keys, and a cache hit after a heph with all features, and the other way round:
/// also out of the remote cache, where a plugin still has that.
async fn only_these_are_refused(off: &[&Feature], refused: &[(&str, String)]) {
    for first in [true, false] {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let notes = dir.path().join("notes");
        std::fs::create_dir(&notes).expect("a directory");
        std::fs::write(notes.join("ran"), "").expect("a file");
        let [home, elsewhere] = ["home", "elsewhere"].map(|home| dir.path().join(home));
        // Each heph's hook has a file of its own: it may still write when its heph is gone.
        let heph = |home: &Path, on, heard: &str| {
            let off = if on { &[] } else { off };
            workspace(home, &notes, &notes.join(heard), off)
        };

        let engine = heph(&home, first, "first");
        written(&engine, "//a:own").await;
        assert_eq!(runs(&notes), ["own"], "first on: {first}");
        let (before, ran) = all(&engine, &notes, refused).await;
        for (addr, Built { text, .. }) in &before {
            // Each has what its plugins gave it.
            let has = match *addr {
                "//a:own" => "own",
                "//a:in_runner" => "in f",
                "//a:shown" => "a credential",
                "//a:made" => "made of ownan artifact",
                "//a:runner.json" => "\"elsewhere\"",
                _ => "a/asked",
            };
            assert!(text.contains(has), "{addr}: {text}");
        }
        let others = TARGETS.len() - refused.len() - 1;
        assert!(ran.len() >= others, "first on: {first}: {ran:?}");
        drop(engine);

        let heard = notes.join("second");
        let engine = heph(&home, !first, "second");
        let (after, ran) = all(&engine, &notes, refused).await;
        assert_eq!(after, before, "first on: {first}");
        assert_eq!(ran, [""; 0], "first on: {first}: each is a cache hit");
        let hears = async {
            while !text_of(&heard).contains("//a:own\n") {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        if first && off.contains(&&f::HOOK) {
            // The plugin has let go of its hook, which writes that.
            let heard = text_of(&heard);
            assert!(!heard.contains("//"), "there is no hook: {heard}");
        } else {
            let hears = tokio::time::timeout(LONG, hears).await;
            hears.expect("the hook is told of the cache hit");
        }

        let elsewhere = heph(&elsewhere, !first, "elsewhere");
        let own = built(elsewhere, "//a:own").await;
        let (_, there) = before.first().expect("its first target");
        assert_eq!(own, *there, "first on: {first}");
        // Both hephs need the plugin's cache for a hit in it.
        let hit = off.iter().all(|off| **off != f::CACHE_BACKEND);
        let ran: &[&str] = if hit { &[] } else { &["own"] };
        assert_eq!(
            runs(&notes),
            ran,
            "first on: {first}: from the remote cache"
        );

        let without = if first {
            engine.clone()
        } else {
            heph(&home, false, "last")
        };
        for (addr, wanted) in refused {
            let why = made(without.clone(), addr).await.expect_err(addr);
            let why = format!("{why:#}");
            assert!(why.contains(wanted), "{addr}: no {wanted:?} in {why}");
        }
        assert_eq!(runs(&notes), [""; 0], "none of them has begun");

        drop((engine, without));
        let hephs = [("first", first), ("second", !first), ("elsewhere", !first)];
        let last = (!first).then_some(("last", false));
        for (heard, on) in hephs.into_iter().chain(last) {
            gone(&notes.join(heard), if on { &[] } else { off }).await;
        }
    }
}

/// Without any that `off` has, whatever needs one is refused with the text that it has alone.
async fn what_needs_one_is_refused(off: &[&Feature], names: &[&str]) {
    let refused = REFUSED.iter().filter(|(of, ..)| names.contains(&of.name));
    let mut count = 0;
    for (feature, lacks, upgrade) in refused {
        count += 1;
        let name = feature.name;
        let sentence = format!("{lacks} `{name}`: {}; {upgrade}", feature.effect);
        for (used, end) in uses(feature, off).await {
            let why = format!("{:#}", end.expect_err(used));
            assert!(why.contains(&sentence), "{name}, {used}: {why}");
        }
    }
    assert_eq!(count, names.len());
}

fn of(side: Side) -> Vec<&'static Feature> {
    let all = f::ALL.iter().copied();
    all.filter(|feature| feature.side == side).collect()
}

/// It hangs if anything waits for what the other side does not have.
async fn ends(test: impl Future<Output = ()>) {
    let ended = tokio::time::timeout(LONG * 4, test).await;
    ended.expect("it does not hang");
}

/// What is left of a plugin then is that it is loaded, but for one with a provider. heph's own targets
/// are as they were.
#[tokio::test(flavor = "multi_thread")]
async fn without_all_that_plugins_provide_only_hephs_own_is_built() {
    let off = of(Side::Plugin);
    assert_eq!(off.len(), 14);
    let refused = [
        ("//a:in_runner", without("runs_elsewhere", &f::RUNNER)),
        // It lacks its presenter too, which is asked for below: heph asks for the source first.
        ("//a:shown", without("signs_in", &f::CREDENTIAL_SOURCE)),
        ("//a:made", without("makes", &f::DRIVER)),
        // Its plugin is refused as a whole, so nobody has it.
        ("//a:reads_quietly", "target not found".to_owned()),
    ];
    ends(only_these_are_refused(&off, &refused)).await;
    ends(what_needs_one_is_refused(&off, &["provider"])).await;

    let dir = hcore::fsutil::tempdir().expect("a directory");
    let heard = dir.path().join("heard");
    let engine = workspace(dir.path(), dir.path(), &heard, &off);
    let functions = engine.function_registry();
    let why = functions
        .resolve("makes", "it")
        .map(drop)
        .expect_err("none");
    let why = format!("{why:#}");
    assert!(why.contains(&without("makes", &f::FUNCTION)), "{why}");
    let why = engine.presenter("acts").map(drop).expect_err("none");
    let why = format!("{:#}", anyhow::Error::from(why));
    let wanted = without("acts", &f::CREDENTIAL_PRESENTER);
    assert!(why.contains(&wanted), "{why}");
    drop((functions, engine));
    gone(&heard, &off).await;
}

/// Every component is there, with what it can always do: only what a target uses besides is refused.
#[tokio::test(flavor = "multi_thread")]
async fn without_any_ability_only_what_uses_one_is_refused() {
    let mut off = of(Side::Plugin);
    off.retain(|feature| feature.class != Class::Kind);
    assert_eq!(off.len(), 5);
    // Its presenter renders config keys, which only a merge makes something of.
    let merge = &f::CREDENTIAL_PRESENTER_MERGE;
    let why = format!(
        "the plugin was built without `{}`: {}; install a newer release of the plugin",
        merge.name, merge.effect
    );
    ends(only_these_are_refused(&off, &[("//a:shown", why)])).await;
    let names = [
        "credential_presenter.merge",
        "credential_presenter.helper",
        "credential_presenter.listener",
        "credential_source.sign_in",
    ];
    // Without the fifth, `runner.host_route`, nothing here is refused: `//a:in_runner` is built above.
    ends(what_needs_one_is_refused(&off, &names)).await;
}

/// Every component is there, and every target.
#[tokio::test(flavor = "multi_thread")]
async fn without_all_that_heph_provides_every_target_is_the_same() {
    let off = of(Side::Heph);
    assert_eq!(off.len(), 3);
    ends(only_these_are_refused(&off, &[])).await;
    ends(what_needs_one_is_refused(
        &off,
        &["plugin.assets", "run.attached"],
    ))
    .await;
}
