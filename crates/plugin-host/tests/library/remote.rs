//! heph's remote cache over a plugin's backend: `fixture/cache.rs`, in an engine that runs a target.

use super::*;
use hbuiltins::pluginstatictarget::Target;
use hcore::hartifactcontent::WalkEntryKind;
use hengine::engine::fault_provider::{FaultProvider, Faults};
use hengine::engine::{MissingBackend, RemoteCacheDef};
use hplugin::cache_backend::{CacheBackend, OpenRequest};
use hplugin_exec::pluginexec;
use std::io::Read as _;
use std::sync::atomic::Ordering;
use tokio::runtime::Runtime;

/// An engine in `home` with the cache `name` at `uri`, whose backend says `remedy`, and a target that
/// writes another text each time it runs.
fn engine(home: &Path, name: &str, uri: &str, remedy: Option<&str>) -> Arc<Engine> {
    let mut engine = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: name.to_owned(),
            uri: uri.to_owned(),
            read: true,
            write: true,
            concurrency: 4,
            endpoint: None,
            region: remedy.map(str::to_owned),
            credential: None,
        }],
        ..Config::for_tests(home)
    })
    .expect("an engine");
    let target = Target {
        addr: "//a:random".to_owned(),
        driver: "bash".to_owned(),
        run: Some("echo $RANDOM $RANDOM $RANDOM > $OUT".to_owned()),
        out: [(String::new(), vec!["out".to_owned()])].into(),
        ..Target::default()
    };
    let targets = FaultProvider::new(vec![target], Faults::default()).expect("a provider");
    engine
        .register_provider(|_| Box::new(targets))
        .expect("the provider");
    engine
        .register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .expect("the driver");
    let backends = loaded("open_caches").expect("a plugin").cache_backends;
    let parts = |_: &PluginInit| Ok(PluginParts::default().with_cache_backends(backends));
    engine
        .register_plugin("open_caches", parts)
        .expect("a plugin");
    engine
        .finish_remote_caches(MissingBackend::Fail)
        .expect("the plugin has the scheme");
    Arc::new(engine)
}

/// What the target wrote, out of the result that heph gives a caller.
fn text(result: &EResult) -> String {
    let mut text = String::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("the output") {
            if let WalkEntryKind::File { mut data, .. } = entry.expect("a file").kind {
                data.read_to_string(&mut text).expect("its text");
            }
        }
    }
    text
}

/// The cache as its own user sees it, without heph's remote cache in between.
async fn direct(uri: &str) -> Arc<dyn CacheBackend> {
    struct Nothing;
    #[async_trait::async_trait]
    impl hplugin::cache_backend::BackendContext for Nothing {
        async fn material(&self) -> anyhow::Result<hplugin::credential::Material> {
            anyhow::bail!("there is none")
        }
    }
    let backends = loaded("open_caches").expect("a plugin").cache_backends;
    let backend = backends.first().expect("one backend");
    let request = OpenRequest {
        uri: uri.to_owned(),
        concurrency: 1,
        options: Default::default(),
        cache_env_prefix: "HEPH_CACHE_X_".to_owned(),
        env: Vec::new(),
        credentialed: false,
    };
    let opened = backend.open(Arc::new(Nothing), request).await;
    opened.expect("a cache").backend
}

/// The target's text from a heph of its own, with nothing in its local cache. This heph is killed as
/// soon as a write to the cache hangs, or ends once all of them have.
fn run(uri: &str) -> String {
    run_with("shared", uri, None)
}

fn run_with(name: &str, uri: &str, remedy: Option<&str>) -> String {
    let home = hcore::fsutil::tempdir().expect("a directory");
    let runtime = Runtime::new().expect("a runtime");
    let text = runtime.block_on(async {
        let engine = engine(home.path(), name, uri, remedy);
        let what = parse_addr("//a:random").expect("an address");
        let state = engine.new_state();
        let all = ResultOptions::default();
        let result = engine
            .clone()
            .result_addr(state.clone(), &what, OutputMatcher::All, &all);
        let result = tokio::time::timeout(LONG, result).await;
        let text = text(&result.expect("it does not hang").expect("a result"));
        let writes = state.bg_pending();
        drop(state);
        let ended = async {
            let cache = direct(uri).await;
            while writes.load(Ordering::Acquire) > 0
                && !cache.exists("hangs").await.expect("an answer")
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let ended = tokio::time::timeout(LONG, ended).await;
        ended.expect("its writes end, or one hangs");
        text
    });
    runtime.shutdown_timeout(LONG);
    text
}

/// A cache that says `cancelled` by itself, to a read or to a write, is one that doesn't work. The build
/// goes on without it.
#[test]
fn a_cache_that_gives_up_ends_no_build() {
    listen();
    let uri = "toy://gives_up-gives_up/";
    assert_ne!(run(uri), run(uri), "no hit, and no end");
    let shown = lines("engine::engine::remote_cache");
    let warns = |(level, _, line): &(Level, _, String)| {
        *level == Level::WARN && line.contains("giving up: cancelled")
    };
    assert!(shown.iter().any(warns), "{shown:?}");
}

/// The one warning that a person reads of a cache that is refused ends with the command that its backend
/// says, made fit for a line: no secret that heph knows, no second line, no control character, and cut.
/// A backend without one has no such words, and one that says an empty text has them around nothing.
#[test]
fn the_warning_of_a_refused_cache_has_its_backends_remedy() {
    const WORDS: &str = "To sign in again, run `";
    listen();
    // The second is a secret that is written otherwise once it is escaped.
    let secrets = ["remedy-secret-0123", "remedy\x1bsecret-4567"];
    logs::add_log_redaction("//a:remedy", secrets);
    let [plain, control] = secrets;
    // The secret lies across the place of the cut: cut first, 12 bytes of it would stay, unfound.
    let filler = "x".repeat(1021 - "toy  ".len() - 12);
    let split = format!("toy {filler} {plain} zzzzzzzz");
    let hidden = format!("toy login --key {plain} --pin {control} --now");
    let escaped = ("toy login\n2 \x1b[2Jfiles", "toy login\\n2 \\x1b[2Jfiles");
    let cut = format!("toy {filler} [redacted] z…");
    let cases = [
        ("refused-none", None, None),
        ("refused-empty", Some(""), Some("")),
        ("refused-set", Some("toy login é"), Some("toy login é")),
        (
            "refused-secret",
            Some(&*hidden),
            Some("toy login --key [redacted] --pin [redacted] --now"),
        ),
        ("refused-lines", Some(escaped.0), Some(escaped.1)),
        ("refused-split", Some(&*split), Some(&*cut)),
    ];
    for (name, says, shown) in cases {
        run_with(name, &format!("toy://auth-auth/{name}"), says);
        let of = format!("remote cache {name:?}: authentication failed");
        let lines = lines("engine::engine::remote_cache");
        let warned: Vec<_> = lines
            .iter()
            .filter(|(level, _, line)| *level == Level::WARN && line.starts_with(&of))
            .collect();
        let [(_, _, line)] = &warned[..] else {
            panic!("{name}: one warning: {warned:?}");
        };
        match shown {
            Some(shown) => assert!(line.contains(&format!("{WORDS}{shown}`")), "{name}: {line}"),
            None => assert!(!line.contains(WORDS), "{name}: {line}"),
        }
        assert!(!line.contains("remedy-sec") && !line.contains(['\n', '\x1b']));
    }
}

/// What a write that fails, is cut off or lies has left in a store is nothing to heph, whichever
/// object it was: the next heph runs the target again.
#[test]
fn a_half_object_is_never_a_hit() {
    let first = run("toy://whole-whole/");
    assert_eq!(run("toy://whole-whole/"), first, "a whole one is a hit");
    for uri in [
        "toy://fails-whole/",
        "toy://never-whole/",
        "toy://lies-whole/",
        "toy://whole-fails/",
        "toy://whole-never/",
        "toy://whole-lies/",
    ] {
        let first = run(uri);
        let runtime = Runtime::new().expect("a runtime");
        let halves = runtime.block_on(async { direct(uri).await.exists("halves").await });
        assert!(halves.expect("an answer"), "{uri} has half an object");
        assert_ne!(run(uri), first, "{uri}");
    }
}
