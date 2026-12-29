//! A kind of component that heph and a plugin do not both have: the plugin's components of it are left
//! out, and the rest of the plugin works.

use super::protocol_load::support::Plugin;
use super::protocol_load::{KINDS, LIBRARY, ONE_AT_A_TIME, made_or_not, ran};
use engine::engine::{Config, Engine, MissingBackend, RemoteCacheDef};
use hplugin_abi::feature::Class;
use hplugin_abi::protocol::features;
use std::path::Path;
use std::sync::Arc;

/// The plugin that is loaded from now on says that it lacks `feature`, for as long as the library that
/// this returns is open.
pub(super) fn lacks(plugin: &Plugin, feature: &str) -> libloading::Library {
    type Lacks = unsafe extern "C" fn(*const u8, usize);
    let library = plugin.dir.path().join(&plugin.library);
    // SAFETY: the library that the engine loads, which does nothing as it is opened.
    let library = unsafe { libloading::Library::new(library) }.expect("the library");
    // SAFETY: `fixture/lacks.rs` has it with this signature.
    let lacks = unsafe { library.get::<Lacks>(b"fixture_lacks") }.expect("its setter");
    // SAFETY: the bytes of a text, with their length.
    unsafe { lacks(feature.as_ptr(), feature.len()) };
    library
}

/// The plugin `every` in an engine whose one cache is on a store of the plugin's.
fn loaded(plugin: &Plugin, root: &Path) -> anyhow::Result<Engine> {
    let mut engine = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".to_owned(),
            uri: "every://it".to_owned(),
            read: true,
            write: true,
            concurrency: 1,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root)
    })?;
    let ran = root.join("ran").display().to_string();
    plugin.register(&mut engine, "every", KINDS, [("ran", ran.into())])?;
    Ok(engine)
}

/// Its manifest lists all kinds, as it does for a plugin that is newer than this heph. Each kind is off
/// in turn: the plugin loads without its components, whoever names one is told why there is none, and
/// all else is as with the kind, to the keys of its targets.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_kind_that_is_off_is_left_out_and_the_rest_works() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let root = root.path();
    let plugin = Plugin::new(LIBRARY);
    let (user, makes) = ("//every:user", "//every:user;//every:dep;");
    let engine = Arc::new(loaded(&plugin, root).expect("a plugin"));
    let all = serde_json::to_value(engine.plugins()).expect("JSON");
    assert_eq!(made_or_not(engine, user).await.expect("a build"), makes);
    assert_eq!(ran(root), "dep user ");

    let mut kinds = 0;
    for kind in features::ALL.iter().filter(|f| f.class == Class::Kind) {
        let _open = lacks(&plugin, kind.name);
        let engine = loaded(&plugin, root);
        if kind.name == "provider" {
            let refused = format!(
                "{:#}",
                engine.err().expect("nobody would see that it is gone")
            );
            assert!(refused.contains("`provider`: a plugin that"), "{refused}");
            continue;
        }
        kinds += 1;
        let engine = Arc::new(engine.unwrap_or_else(|why| panic!("{}: {why:#}", kind.name)));
        let (listed, none) = match kind.name {
            "driver" => ("drivers", serde_json::json!([])),
            "function" => ("functions", serde_json::json!([])),
            "hook" => ("hooks", serde_json::json!(0)),
            "runner" => ("runners", serde_json::json!([])),
            "credential_presenter" => ("presenters", serde_json::json!([])),
            "credential_source" => ("sources", serde_json::json!([])),
            "cache_backend" => ("cache_backends", serde_json::json!([])),
            // It has none (`hosted.rs` has a plugin with one).
            "host" => ("hosts", serde_json::json!([])),
            new => panic!("say here what is missing of a plugin without {new}"),
        };
        let mut rest = all.clone();
        let every = rest.as_array_mut().expect("a list").iter_mut();
        let every = { every }.find(|it| it["name"] == "every");
        every.expect("the plugin")[listed] = none;
        let has = serde_json::to_value(engine.plugins()).expect("JSON");
        assert_eq!(has, rest, "{}", kind.name);

        let asked = match kind.name {
            "driver" => made_or_not(engine.clone(), user).await.err(),
            _ => {
                let made = made_or_not(engine.clone(), user).await;
                assert_eq!(made.expect("a build"), makes, "{}", kind.name);
                assert_eq!(ran(root), "", "{}", kind.name);
                None
            }
        };
        let functions = engine.function_registry();
        let functions = functions.resolve("every", "says").map(drop);
        let caches = engine.finish_remote_caches(MissingBackend::Fail);
        let presenter = engine.presenter("every.shows").map(drop);
        let asked = match kind.name {
            "function" => functions.err(),
            "cache_backend" => caches.err(),
            "credential_presenter" => presenter.map_err(anyhow::Error::from).err(),
            _ => {
                functions.expect("its function");
                caches.expect("its store");
                presenter.expect("its presenter");
                asked
            }
        };
        // Nothing asks for a hook. A runner and a source are asked for by what the engine keeps to
        // itself: `a_kind_that_is_off_says_why_to_whoever_asks` in `protocol_load.rs` has them.
        // And a host is only named in a manifest.
        if ["hook", "runner", "credential_source", "host"].contains(&kind.name) {
            continue;
        }
        let why = format!("{:#}", asked.expect("there is none"));
        let says = format!(
            "plugin `every` is loaded without its {}: the plugin was built without `{}`: {}; install a \
             newer release of the plugin",
            listed.replace('_', " "),
            kind.name,
            kind.effect
        );
        assert!(why.contains(&says), "{}: {why}", kind.name);
    }
    assert_eq!(kinds, 8);
}

/// That is not said of a kind that both have: this library has no such component.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_a_kind_that_is_on_has_to_be_there() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let root = hcore::fsutil::tempdir().expect("tempdir");
    let mut engine = Engine::new(Config::for_tests(root.path())).expect("an engine");
    let (_ours, fd) = super::protocol_load::support::socket();
    let only_a_function = [("process", fd.into())];
    let refused = Plugin::new(LIBRARY).register(&mut engine, "every", KINDS, only_a_function);
    let refused = format!("{:#}", refused.expect_err("it lacks what it lists"));
    assert!(refused.contains("which returned none"), "{refused}");
}
