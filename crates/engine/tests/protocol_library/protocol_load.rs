//! An engine with a real plugin library: over which interface it is loaded, and that nothing else
//! depends on that.
//!
//! The libraries are examples of this crate, in `fixture/`. Cargo builds them when all of the crate's
//! tests are run, but not for `--test protocol_library` alone: `cargo build -p engine --examples
//! --features plugin-protocol` first, and after a change to them.

#[path = "../support/mod.rs"]
pub(super) mod support;

#[path = "../fixture/every/mod.rs"]
#[expect(dead_code, reason = "only its drivers are linked in")]
mod every;

use engine::engine::{
    Config, Discovery, EResult, Engine, OutputMatcher, PluginParts, ResultOptions,
};
use every::{DRIVERS, It, Makes};
use futures::TryStreamExt as _;
use hcore::hartifactcontent::WalkEntryKind;
use hcore::hmemoizer::{MultiError, downcast_chain_ref};
use hmodel::htaddr::parse_addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::error::is_cancelled;
use hplugin_abi::agree::Refused;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use support::{Plugin, Process, socket};

/// Held by each test: on macOS, a process started while another test makes a
/// socket pair could inherit it, and then that socket never ends.
pub(super) static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The kinds of the plugin in `fixture/every`, as a manifest has them.
pub(super) const KINDS: &[&str] = &[
    "providers",
    "drivers",
    "functions",
    "hooks",
    "runners",
    "presenters",
    "sources",
    "cache_backends",
];

fn engine(root: &Path) -> Engine {
    Engine::new(Config::for_tests(root)).expect("an engine")
}

/// The entry through which `plugin` was loaded: its function says so in its signature.
fn entry(engine: &Engine, plugin: &str) -> String {
    let functions = engine.functions();
    let mut says = functions.iter().filter(|(of, ..)| of == plugin);
    let (.., signature) = says.next().expect("its function");
    let (_, entry) = signature.split_once('(').expect("a signature");
    let (entry, _) = entry.split_once(':').expect("an argument");
    entry.to_owned()
}

/// Loads the library `library` as the plugin `every`, whose runs are noted in the file `ran` of `root`.
fn loaded(library: &str, root: &Path) -> Engine {
    let mut engine = engine(root);
    let ran = root.join("ran").display().to_string();
    Plugin::new(library)
        .register(&mut engine, "every", KINDS, [("ran", ran.into())])
        .expect("a plugin");
    engine
}

/// Has `engine` read the BUILD files of its workspace.
fn reads_build_files(engine: &mut Engine) {
    let registered = engine.register_provider(|init| {
        Box::new(hplugin_buildfile::pluginbuildfile::Provider::new(
            init.root.clone(),
            init.runtime.clone(),
            init.functions.clone(),
        ))
    });
    registered.expect("the provider of BUILD files");
}

/// Makes the package `p` of `root`, with this BUILD file.
fn write_p(root: &Path, build: &str) {
    let package = root.join("p");
    std::fs::create_dir(&package).expect("a package");
    std::fs::write(package.join("BUILD"), build).expect("a BUILD file");
}

async fn built(engine: Arc<Engine>, addr: &str) -> anyhow::Result<Arc<EResult>> {
    let addr = parse_addr(addr).expect("an address");
    let state = engine.new_state();
    let all = ResultOptions::default();
    engine
        .result_addr(state, &addr, OutputMatcher::All, &all)
        .await
}

/// The text of what `addr` makes.
async fn made(engine: Arc<Engine>, addr: &str) -> String {
    made_or_not(engine, addr).await.expect("a build")
}

/// The same, or why there is none.
pub(super) async fn made_or_not(engine: Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let result = built(engine, addr).await?;
    let mut text = String::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("its files") {
            if let WalkEntryKind::File { mut data, .. } = entry.expect("a file").kind {
                data.read_to_string(&mut text).expect("its text");
            }
        }
    }
    Ok(text)
}

/// What ran since this was asked last.
pub(super) fn ran(root: &Path) -> String {
    let file = root.join("ran");
    let ran = std::fs::read_to_string(&file).unwrap_or_default();
    std::fs::write(&file, "").expect("the file of the runs");
    ran
}

#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_library_is_loaded_over_the_new_interface_if_it_has_that() {
    let _alone = ONE_AT_A_TIME.lock().await;
    for (library, over) in [
        ("both_entries", "new_entry"),
        ("todays_entry", "todays_entry"),
    ] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        assert_eq!(entry(&loaded(library, root.path()), "every"), over);
    }
}

/// A library with neither entry is refused in today's words.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_library_that_is_no_plugin_is_refused_as_today() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let refused = Plugin::new("no_entry").register(&mut engine(root.path()), "every", KINDS, []);
    let refused = format!("{:#}", refused.expect_err("it is no plugin"));
    assert!(refused.contains("load plugin library "), "{refused}");
    assert!(refused.contains("it reports no ABI version"), "{refused}");
}

/// Of three, each says for itself what to do. A refusal stays typed, and nothing is said around it.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_every_plugin_that_does_not_load_says_why() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let [text, later, fails] = ["no_entry", "later_entry", "both_entries"].map(Plugin::new);
    let library = text.dir.path().join(&text.library);
    std::fs::write(&library, "no library").expect("a text");
    let at = |plugin: &Plugin, name| plugin.dir.path().join(format!("{name}.json"));
    let cases = [
        (
            text.named("text", KINDS, []),
            Some("broken"),
            format!(
                "plugin \"text\" test ({}) is not a usable heph plugin: it is not a shared library, or \
                 it is damaged. Give the path of the library that the plugin's build made. Use \
                 another release of \"text\", or report this to its author. If you build it yourself, \
                 correct it and rebuild it.",
                library.display()
            ),
        ),
        (
            later.named("later", KINDS, []),
            Some("plugin_too_new"),
            format!(
                "plugin \"later\" test (manifest {}) needs a newer heph than this one. Upgrade heph, \
                 or use an older release of \"later\".",
                at(&later, "later").display()
            ),
        ),
        (
            fails.named("fails", KINDS, [("process", "x".into())]),
            None,
            format!(
                "instantiating plugin \"fails\" (host core.native, manifest {}): starting the plugin \
                 \"fails\": a descriptor is a number",
                at(&fails, "fails").display()
            ),
        ),
    ];
    let (plugins, says): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|(plugin, reason, says)| (plugin.expect("a manifest"), (reason, says)))
        .unzip();
    let failed = engine(root.path()).register_plugins(&plugins);
    let failed = failed.expect_err("none loads");
    let failed = &downcast_chain_ref::<MultiError>(&failed)
        .expect("all of them")
        .0;
    let said = failed.iter().map(|why| {
        let refused = downcast_chain_ref::<Refused>(why);
        (refused.map(|why| why.reason.code()), format!("{why:#}"))
    });
    assert_eq!(said.collect::<Vec<_>>(), says);
}

/// An author sets a variable to try the plugin against an older heph. In a process of its own, since
/// the environment is the whole process's.
#[test]
fn protocol_a_heph_that_holds_something_back_loads_as_an_older_one() {
    let child = "protocol_load::protocol_in_a_heph_that_holds_assets_back";
    for (value, says) in [
        (
            "plugin.assets",
            "reading asset \"note\": the plugin's connection cannot carry `plugin.assets`",
        ),
        (
            "nothing_like_it",
            "HEPH_PROTOCOL_WITHOUT names \"nothing_like_it\"",
        ),
    ] {
        let run = std::process::Command::new(std::env::current_exe().expect("this test"))
            .args([child, "--exact", "--ignored", "--nocapture"])
            .env("HEPH_PROTOCOL_WITHOUT", value)
            .output()
            .expect("it runs");
        let out = String::from_utf8_lossy(&run.stdout).into_owned();
        assert!(run.status.success(), "{out}");
        assert!(out.contains("1 passed"), "{out}");
        let refused = out.lines().find(|line| line.contains("refused: "));
        assert!(refused.is_some_and(|line| line.contains(says)), "{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the test above, with its environment"]
async fn protocol_in_a_heph_that_holds_assets_back() {
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let library = Plugin::new("both_entries");
    let refused = library.register(&mut engine(root.path()), "every", KINDS, []);
    println!("refused: {:#}", refused.expect_err("it reads an asset"));
}

/// Over both interfaces, every component has the same name and declares the same.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_every_kind_is_registered_as_over_todays_interface() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let registered = |library| {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let engine = loaded(library, root.path());
        let plugins = engine.plugins();
        let every = plugins.iter().find(|plugin| plugin.name == "every");
        let mut every = serde_json::to_value(every.expect("the plugin")).expect("JSON");
        // It names the directory of the library.
        every.as_object_mut().expect("an object").remove("source");
        let schema = |name: &str| format!("{:?}", engine.driver_schema(name));
        (
            every,
            DRIVERS.map(|name| schema(&format!("every.{name}"))),
            engine.remote_cache_kinds(),
        )
    };
    let (new, schemas, kinds) = registered("both_entries");
    assert_eq!(
        new,
        serde_json::json!({
            "name": "every",
            "provider": "every",
            "drivers": ["every.also_makes", "every.makes", "every.tells"],
            "functions": ["heph.every.says"],
            "hosts": [],
            "runners": ["every"],
            "hooks": 1,
            "cache_backends": [{"name": "every.stores", "schemes": ["every"], "https_hosts": []}],
            "presenters": ["every.shows"],
            "sources": ["every.obtains"],
        })
    );
    assert_eq!((new, schemas, kinds), registered("todays_entry"));
}

/// What a plugin says about credentials arrives too: heph refuses a plugin that has only that.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_declaration_without_a_component_is_refused() {
    let _alone = ONE_AT_A_TIME.lock().await;
    for library in ["both_entries", "todays_entry"] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let only = [("only", "credentials".into())];
        let refused = Plugin::new(library).register(&mut engine(root.path()), "every", KINDS, only);
        let refused = format!("{:#}", refused.expect_err("it has no component"));
        let why = "returned only a credential declaration";
        assert!(refused.contains(why), "{library}: {refused}");
    }
}

/// Whatever the one kind is that a plugin has, it loads, is listed without a provider, and is not in
/// the way of what asks all providers. Another plugin without one makes a target of a BUILD file.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugin_needs_no_provider() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let kinds = KINDS.iter().filter(|kind| **kind != "providers");
    for (library, &kind) in ["both_entries", "todays_entry"]
        .iter()
        .flat_map(|library| kinds.clone().map(move |kind| (library, kind)))
    {
        let of = format!("{kind} of {library}");
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let mut engine = engine(root.path());
        // The name of its target comes from the plugin's function, if it has that.
        let name = match kind {
            "functions" => "heph.every.says(\"\")",
            _ => "\"it\"",
        };
        let build = format!("target(name = {name}, driver = \"maker.makes\", needs = \"\")");
        write_p(root.path(), &build);
        reads_build_files(&mut engine);
        let library = Plugin::new(library);
        let ran = root.path().join("ran").display().to_string();
        let plugins = [("every", kind), ("maker", "drivers")].map(|(name, only)| {
            let options = [("only", only.into()), ("ran", ran.clone().into())];
            library.named(name, &[only], options).expect("a manifest")
        });
        engine.register_plugins(&plugins).expect(&of);

        let listed = engine.plugins().into_iter().find(|it| it.name == "every");
        let listed = serde_json::to_value(listed.expect("the plugin")).expect("JSON");
        assert_eq!(listed["provider"], serde_json::Value::Null, "{of}");
        for other in KINDS.iter().filter(|kind| **kind != "providers") {
            let has = match &listed[other] {
                serde_json::Value::Array(names) => !names.is_empty(),
                count => count != 0,
            };
            assert_eq!(has, *other == kind, "{other}, {of}");
        }
        assert!(engine.provider_state_schema("every").is_none(), "{of}");

        let engine = Arc::new(engine);
        let all = Matcher::PackagePrefix(PkgBuf::from(""));
        let packages = engine.packages(&all, &engine.new_state()).await;
        let packages = packages.expect(&of);
        assert!(packages.contains(&"p".to_owned()), "{packages:?}, {of}");
        let targets = engine
            .clone()
            .query_existing(engine.new_state(), &all, Discovery::Complete);
        let targets: Vec<_> = targets.try_collect().await.expect(&of);
        let targets: Vec<_> = targets.iter().map(ToString::to_string).collect();
        assert_eq!(targets, ["//p:it"], "{of}");

        assert_eq!(made(engine.clone(), "//p:it").await, "//p:it;", "{of}");
        // Where a plugin's provider would have a target, there is none.
        let missing = parse_addr("//every:user").expect("an address");
        let everything = ResultOptions::default();
        let missing = engine.clone().result_addr(
            engine.new_state(),
            &missing,
            OutputMatcher::All,
            &everything,
        );
        let missing = missing.await.err().expect("no such target");
        assert_eq!(
            format!("{missing:#}"),
            "target failed: //every:user: target not found: //every:user",
            "{of}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn protocol_one_library_can_be_two_plugins() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let mut engine = engine(root.path());
    let library = Plugin::new("both_entries");
    let ran = root.path().join("ran").display().to_string();
    let plugins = ["one", "two"].map(|name| {
        let named = library.named(name, KINDS, [("ran", ran.clone().into())]);
        named.expect("a manifest")
    });
    engine.register_plugins(&plugins).expect("two plugins");
    let engine = Arc::new(engine);
    for name in ["one", "two"] {
        assert_eq!(entry(&engine, name), "new_entry");
        let made = made(engine.clone(), &format!("//{name}:user")).await;
        assert_eq!(made, format!("//{name}:user;//{name}:dep;"));
    }
}

/// What was built over one interface is in the cache for the other: both give a target the same key.
/// So a user's cache outlives the change of the interface, and a heph without the new one shares it.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_target_has_the_same_key_over_both_interfaces() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (new, today) = ("both_entries", "todays_entry");
    for (first, then) in [(new, today), (today, new)] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let root = root.path();
        for (library, runs) in [(first, "dep user "), (first, ""), (then, "")] {
            let made = made(Arc::new(loaded(library, root)), "//every:user").await;
            assert_eq!(made, "//every:user;//every:dep;");
            assert_eq!(ran(root), runs, "{library} after {first}");
        }
    }
}

/// The plugin `every` as heph's own are: its drivers are linked in.
fn linked_in(root: &Path) -> Engine {
    let mut engine = engine(root);
    let it = Arc::new(It {
        plugin: "every".to_owned(),
        note: "a note".to_owned(),
        ran: Some(root.join("ran").display().to_string()),
    });
    let parts = DRIVERS
        .iter()
        .fold(PluginParts::default(), |parts, driver| {
            parts.with_managed_driver(Box::new(Makes(driver, it.clone())))
        });
    let registered = engine.register_plugin("every", |_| Ok(parts));
    registered.expect("a plugin");
    engine
}

/// The def hash and the `hashin` of `addr`, and the targets that its key has by what they are made
/// from.
async fn key(engine: &Arc<Engine>, addr: &str) -> (String, String, Vec<String>) {
    let parsed = parse_addr(addr).expect("an address");
    let def = engine.clone().get_def(engine.new_state(), &parsed).await;
    let meta = engine.clone().meta(engine.new_state(), &parsed).await;
    let meta = meta.expect(addr);
    let realize = meta.realize.iter().map(|addr| addr.format()).collect();
    let def = def.expect(addr).target_def.hash.clone();
    let def = String::from_utf8(def).expect("a text");
    (def, meta.hashin, realize)
}

/// Over the new interface, a run is told the hash of an input's content exactly when a driver that is
/// linked in is: when the key of its target holds it. All inputs of a target have one id here, so each
/// is told by itself and not by its id. The keys are the same whatever a run is told.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_run_is_told_the_hashes_that_a_linked_in_one_is() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let (plain, ins, both) = ("//p:plain", "//p:ins", "//p:plain //p:ins");
    // The inputs that are hashed, those that aren't, and of which a run is told the hash.
    let rows: [(&str, &str, &[&str]); 9] = [
        (plain, "", &[plain]),
        (ins, "", &[]),
        (both, "", &[plain]),
        ("", plain, &[]),
        ("", ins, &[]),
        (plain, ins, &[plain]),
        (ins, plain, &[]),
        (plain, plain, &[plain]),
        (ins, ins, &[]),
    ];
    let mut build = "\
        target(name = \"plain\", driver = \"every.makes\")\n\
        target(name = \"ins\", driver = \"every.makes\", key_on = \"inputs\")\n"
        .to_owned();
    for (at, (needs, unhashed, _)) in rows.iter().enumerate() {
        build += &format!(
            "target(name = \"told{at}\", driver = \"every.tells\", needs = \"{needs}\", \
             unhashed = \"{unhashed}\")\n"
        );
    }

    let mut keys = Vec::new();
    for of in ["linked in", "both_entries", "todays_entry"] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let root = root.path();
        write_p(root, &build);
        let mut engine = match of {
            "linked in" => linked_in(root),
            library => loaded(library, root),
        };
        reads_build_files(&mut engine);
        let engine = Arc::new(engine);
        let mut hashes = BTreeMap::new();
        for dep in [plain, ins] {
            let dep_built = built(engine.clone(), dep).await.expect("a build");
            let [artifact] = dep_built.artifacts.as_slice() else {
                panic!("{dep} has one output");
            };
            hashes.insert(dep, artifact.hashout().expect("its hash"));
        }
        assert_ne!(hashes[plain], hashes[ins]);

        let mut keys_here = vec![key(&engine, plain).await, key(&engine, ins).await];
        for (at, (needs, unhashed, told)) in rows.iter().enumerate() {
            let addr = format!("//p:told{at}");
            let line = |dep: &str, told: bool| match told {
                true => format!("{dep} {}\n", hashes[dep]),
                false => format!("{dep} none\n"),
            };
            let hashed = needs.split_whitespace();
            let unhashed = unhashed.split_whitespace();
            let mut want: Vec<_> = match of {
                // On purpose: it says every hash, as it always has, until it is deleted.
                "todays_entry" => hashed.chain(unhashed).map(|dep| line(dep, true)).collect(),
                _ => {
                    let hashed = hashed.map(|dep| line(dep, told.contains(&dep)));
                    let unhashed = unhashed.map(|dep| line(dep, false));
                    hashed.chain(unhashed).collect()
                }
            };
            want.sort();
            let got = made(engine.clone(), &addr).await;
            assert_eq!(got, want.concat(), "{of}: {:?}", rows[at]);
            keys_here.push(key(&engine, &addr).await);
        }
        keys.push((of, keys_here));
    }
    let [(_, linked_in), over @ ..] = keys.as_slice() else {
        panic!("three ways");
    };
    // A key that has `ins` by what it is made from says so.
    assert_eq!(linked_in[2].2, [""; 0]);
    assert_eq!(linked_in[3].2, [ins]);
    for (of, keys) in over {
        assert_eq!(keys, linked_in, "{of}");
    }
}

/// What a ctrl-c does: the plugin hears of it, and the build ends as a cancel, for which heph exits
/// with 130, and not as a failure of the target.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugins_run_is_stopped_with_the_build() {
    let _alone = ONE_AT_A_TIME.lock().await;
    for library in ["both_entries", "todays_entry"] {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let engine = Arc::new(loaded(library, root.path()));
        let waits = parse_addr("//every:waits").expect("an address");
        let all = ResultOptions::default();
        let state = engine.new_state();
        let build = (engine.clone()).result_addr(state, &waits, OutputMatcher::All, &all);
        let stop = async {
            while std::fs::read_to_string(root.path().join("ran")).unwrap_or_default() != "waits " {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            engine.cancel_all_requests();
        };
        let both = async { tokio::join!(build, stop) };
        let both = tokio::time::timeout(Duration::from_secs(60), both).await;
        let (stopped, ()) = both.expect("the build ends");
        let why = stopped.err().expect("nothing is built");
        assert!(is_cancelled(&why), "{library}: {why:#}");
        assert_eq!(ran(root.path()), "waits stopped ", "{library}");
    }
}

/// Each engine has its own connection to the plugin, and what the plugin starts ends with that one.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_plugins_processes_live_as_long_as_its_engine() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let library = Plugin::new("both_entries");
    let load = || {
        let root = hcore::fsutil::tempdir().expect("tempdir");
        let mut engine = engine(root.path());
        let (process, fd) = socket();
        library
            .register(
                &mut engine,
                "every",
                &["functions"],
                [("process", fd.into())],
            )
            .expect("a plugin");
        (engine, Process(process), root)
    };
    let (first, mut firsts, _root) = load();
    let (second, mut seconds, _root) = load();
    assert!(firsts.answers(), "its engine lives");

    first.close().await;
    drop(first);
    firsts.assert_ended();
    assert!(seconds.answers(), "its engine lives");

    second.close().await;
    drop(second);
    seconds.assert_ended();

    // Nobody had the library any more, as between two engines of an editor's heph.
    let (third, mut thirds, _root) = load();
    assert!(thirds.answers(), "its engine lives");
    third.close().await;
    drop(third);
    thirds.assert_ended();
}
