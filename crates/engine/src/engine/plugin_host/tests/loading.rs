//! The order that plugins load in when some run on the hosts of others. Gates
//! prove what runs at the same time. A gate or a load that hangs fails its test.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Condvar, mpsc};
use std::time::Duration;

use super::*;
use crate::engine::plugin_load::NotLoaded;

/// How long a gate may stay shut, and how long a load may take. The gate gives
/// up first, so that the load reports the gate's failure.
const GATE: Duration = Duration::from_secs(20);
const LOAD: Duration = Duration::from_secs(60);

type Step = Box<dyn Fn() -> anyhow::Result<()> + Send + Sync>;

fn fails(why: &'static str) -> Option<Step> {
    Some(Box::new(move || anyhow::bail!(why)))
}

/// Opens once `needed` steps have come to it.
struct Gate {
    needed: Mutex<usize>,
    opened: Condvar,
}

impl Gate {
    fn new(needed: usize) -> Arc<Self> {
        Arc::new(Self {
            needed: Mutex::new(needed),
            opened: Condvar::new(),
        })
    }

    fn come(&self) {
        let mut needed = self.needed.lock().expect("gate");
        *needed = needed.saturating_sub(1);
        self.opened.notify_all();
    }

    fn wait(&self) -> anyhow::Result<()> {
        let needed = self.needed.lock().expect("gate");
        let opened = self.opened.wait_timeout_while(needed, GATE, |n| *n > 0);
        anyhow::ensure!(*opened.expect("gate").0 == 0, "a gate never opened");
        Ok(())
    }

    /// A step that comes to the gate and does not wait.
    fn comes(self: &Arc<Self>) -> Option<Step> {
        let gate = Arc::clone(self);
        Some(Box::new(move || {
            gate.come();
            Ok(())
        }))
    }

    /// A step that waits until the gate opens.
    fn waits(self: &Arc<Self>) -> Option<Step> {
        let gate = Arc::clone(self);
        Some(Box::new(move || gate.wait()))
    }
}

/// What a plugin does when it is loaded, beside what its manifest says.
#[derive(Default)]
struct Does {
    fetch: Option<Step>,
    create: Option<Step>,
    /// The local names of the hosts it brings.
    hosts: Vec<&'static str>,
}

fn brings(hosts: &[&'static str]) -> Does {
    Does {
        hosts: hosts.to_vec(),
        ..Does::default()
    }
}

/// The plugins of a test that do more than load, and a log of what happened to
/// every plugin.
#[derive(Default)]
struct World {
    does: HashMap<&'static str, Does>,
    log: Mutex<Vec<String>>,
}

impl World {
    fn new<const N: usize>(does: [(&'static str, Does); N]) -> Arc<Self> {
        Arc::new(Self {
            does: does.into(),
            log: Mutex::default(),
        })
    }

    fn say(&self, what: String) {
        self.log.lock().expect("log").push(what);
    }

    /// The place of `what` in the log. Panics if it did not happen.
    fn when(&self, what: &str) -> usize {
        let log = self.log.lock().expect("log");
        let at = log.iter().position(|w| w == what);
        at.unwrap_or_else(|| panic!("no {what:?} in {log:?}"))
    }

    /// The plugins that `what` happened to, in the order of the log.
    fn all(&self, what: &str) -> Vec<String> {
        let log = self.log.lock().expect("log");
        let all = log.iter().filter_map(|w| w.strip_prefix(what));
        all.map(|name| name.trim_start().to_owned()).collect()
    }
}

struct NamedHook(String);

impl hplugin::hook::Hook for NamedHook {
    fn name(&self) -> String {
        self.0.clone()
    }
    fn on_event(&self, _: &hcore::events::BuildEvent) {}
    fn on_close(&self) {}
}

/// The only host type of these tests, registered under many names. It runs any
/// plugin of its world.
struct WorldHost(Arc<World>);

impl PluginHost for WorldHost {
    fn check_requires(&self, _plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        anyhow::ensure!(
            requires.as_u64() == Some(1),
            "requires level {requires}; this heph provides 1. Upgrade heph"
        );
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        use ComponentKind::{CacheBackends, Hooks, Hosts};
        &[Functions, Drivers, Hooks, CacheBackends, Hosts]
    }
    fn requires_summary(&self) -> String {
        "level 1".to_owned()
    }
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let (world, name) = (&self.0, &init.name);
        let mut kinds: Vec<_> = source.entries.iter().map(|e| e.kind).collect();
        let first = kinds.contains(&ComponentKind::Hooks);
        kinds.retain(|kind| *kind != ComponentKind::Hooks);
        let mut parts = parts(&kinds, None);
        // A plugin on two hosts is instantiated twice. Only the host with its hook
        // logs it and runs its step.
        if !first {
            return Ok(parts);
        }
        world.say(format!("create {name}"));
        parts.hooks.push(Arc::new(NamedHook(name.clone())));
        if let Some(does) = world.does.get(name.as_str()) {
            if let Some(create) = &does.create {
                create()?;
            }
            for local in &does.hosts {
                parts.hosts.push(HostDef {
                    local: (*local).to_owned(),
                    host: Arc::new(Self(Arc::clone(world))),
                });
            }
        }
        Ok(parts)
    }
}

impl StartupFetch for World {
    fn fetch(&self, m: &Manifest, _: &[Selected<'_>]) -> anyhow::Result<PluginAssets> {
        self.say(format!("fetch {}", m.name));
        let does = self.does.get(m.name.as_str());
        if let Some(fetch) = does.and_then(|does| does.fetch.as_ref()) {
            fetch()?;
        }
        Ok(PluginAssets::default())
    }
}

/// Plugin `name` with a hook and functions on the first of `hosts`, and drivers
/// on the second.
fn on(name: &str, hosts: &[&str]) -> Manifest {
    let mut entries = json!({"functions": "lib", "hooks": "lib"});
    if let Some(second) = hosts.get(1) {
        entries["drivers"] = json!({"host": host(second), "path": "lib"});
    }
    manifest(name, Some(hosts[0]), entries)
}

/// [`on`] one host, and with a cache backend. All these backends claim the same
/// scheme.
fn claiming(name: &str, h: &str) -> Manifest {
    let entries = json!({"functions": "lib", "hooks": "lib", "cache_backends": "lib"});
    manifest(name, Some(h), entries)
}

/// [`on`] host `h`, whose plugin is at `url`.
fn with_url(name: &str, h: &str, url: &str) -> Manifest {
    let mut m = on(name, &[h]);
    for entry in &mut m.entries {
        entry.host.url = Some(url.to_owned());
    }
    m
}

/// An engine with two builtins: `top`, whose host `top.s` runs the plugins of
/// `world`, and `plain`, which has no host.
fn engine(world: &Arc<World>) -> Fixture {
    let mut f = fixture(vec![]);
    let top = PluginParts {
        hosts: vec![HostDef {
            local: "s".to_owned(),
            host: Arc::new(WorldHost(Arc::clone(world))),
        }],
        ..Default::default()
    };
    for (name, parts) in [("top", top), ("plain", PluginParts::default())] {
        let registered = f.engine.register_plugin(name, |_| Ok(parts));
        registered.expect("register a builtin");
    }
    f
}

/// Runs `body` on a thread of its own, and fails if that takes too long.
fn in_time<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    let thread = std::thread::spawn(move || done.send(body()).expect("the test waits"));
    match result.recv_timeout(LOAD) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the load hangs"),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().expect_err("it sent nothing"))
        }
    }
}

/// The errors of loading `manifests` into `f` on the current pool, in order.
/// The manifest of a plugin that brings hosts gets an entry for them, on the
/// host that its hook is on.
fn load(
    f: &mut Fixture,
    world: &World,
    mut manifests: Vec<Manifest>,
    gone: NotLoaded,
) -> Vec<String> {
    for m in &mut manifests {
        let brings = (world.does.get(m.name.as_str())).is_some_and(|does| !does.hosts.is_empty());
        let hook = m.entries.iter().find(|e| e.kind == ComponentKind::Hooks);
        if let Some(hook) = hook.filter(|_| brings).cloned() {
            m.entries.push(crate::engine::plugin_manifest::Entry {
                kind: ComponentKind::Hosts,
                ..hook
            });
        }
    }
    let plugins: Vec<_> = manifests.into_iter().map(pending).enumerate().collect();
    let platform = Platform::new("linux", "amd64");
    let Err(err) = f.engine.load_pending(&plugins, &platform, world, gone) else {
        return Vec::new();
    };
    match err.downcast::<hcore::hmemoizer::MultiError>() {
        Ok(all) => all.0.iter().map(|why| format!("{why:#}")).collect(),
        Err(one) => vec![format!("{one:#}")],
    }
}

/// Loads `manifests` on a pool of `threads`, and hands the engine and the errors
/// to `then`.
fn load_then<T: Send + 'static>(
    world: &Arc<World>,
    threads: usize,
    manifests: Vec<Manifest>,
    then: impl FnOnce(&mut Fixture, Vec<String>) -> T + Send + 'static,
) -> T {
    let world = Arc::clone(world);
    in_time(move || {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
        pool.expect("a pool").install(|| {
            let mut f = engine(&world);
            let errors = load(&mut f, &world, manifests, NotLoaded::default());
            then(&mut f, errors)
        })
    })
}

fn errors(world: &Arc<World>, manifests: Vec<Manifest>) -> Vec<String> {
    load_then(world, 4, manifests, |_, errors| errors)
}

/// The hooks of the engine's plugins, which are asked in this order.
fn hooks(f: &Fixture) -> Vec<String> {
    f.engine.hooks.iter().map(|h| h.name()).collect()
}

fn none() -> Vec<String> {
    Vec::new()
}

/// The message for `guest` when the plugin of `host` is not loaded.
fn refused(guest: &str, host: &str) -> String {
    let provider = provider_of(host);
    format!(
        "plugin \"{guest}\" 1.0.0 (manifest {SRC}) runs on host \"{host}\", whose plugin \
         \"{provider}\" is not loaded. Nothing is known to be wrong with \"{guest}\" itself: fix \
         \"{provider}\" first."
    )
}

/// A guest listed before its host loads after it, but is asked before it. When
/// two plugins claim the same thing, the config order decides too which one has
/// it, whichever loads first.
#[test]
fn the_config_order_decides_who_is_asked_not_who_loads() {
    let order = ["guest", "mid", "low", "other"];
    let manifests = || {
        vec![
            on("guest", &["mid.h"]),
            on("mid", &["low.h"]),
            on("low", &["top.s"]),
            on("other", &["top.s"]),
        ]
    };
    let world = World::new([("low", brings(&["h"])), ("mid", brings(&["h"]))]);
    let (errors, hooks_first) = load_then(&world, 4, manifests(), |f, e| (e, hooks(f)));
    assert_eq!(
        (errors, hooks_first.as_slice()),
        (none(), &order.map(str::to_owned)[..])
    );
    let created = |name: &str| world.when(&format!("create {name}"));
    assert!(created("low") < created("mid") && created("mid") < created("guest"));

    // With the config order reversed, the same plugins load, and are asked in the
    // reversed order.
    let mut manifests = manifests();
    manifests.reverse();
    let (errors, mut hooks_last) = load_then(&world, 4, manifests, |f, e| (e, hooks(f)));
    hooks_last.reverse();
    assert_eq!((errors, hooks_last), (none(), hooks_first));

    // `late` is instantiated only after `early`, although `early` is listed after
    // it.
    let gate = Gate::new(1);
    let early = Does {
        create: gate.comes(),
        ..Does::default()
    };
    let low = Does {
        fetch: gate.waits(),
        ..brings(&["h"])
    };
    let world = World::new([("early", early), ("low", low)]);
    let manifests = vec![
        claiming("late", "low.h"),
        on("low", &["top.s"]),
        claiming("early", "top.s"),
    ];
    let clashes = self::errors(&world, manifests);
    assert!(world.when("create early") < world.when("create late"));
    let [error] = &clashes[..] else {
        panic!("{clashes:?}");
    };
    assert!(
        error.contains("cache backends of plugin \"early\"") && error.contains("\"late\""),
        "{error}"
    );
}

/// A guest waits for its own hosts, for all of them, and for nothing else.
#[test]
fn a_guest_starts_when_its_own_hosts_are_in() {
    // `slow` is fetched only once `guest` is instantiated.
    let gate = Gate::new(1);
    let slow = Does {
        fetch: gate.waits(),
        ..brings(&["h"])
    };
    let guest = Does {
        create: gate.comes(),
        ..Does::default()
    };
    let world = World::new([("slow", slow), ("fast", brings(&["h"])), ("guest", guest)]);
    let manifests = vec![
        on("slow", &["top.s"]),
        on("guest", &["fast.h"]),
        on("fast", &["top.s"]),
        on("slow_guest", &["slow.h"]),
    ];
    assert_eq!(load_then(&world, 2, manifests, |_, e| e), none());
    assert!(world.when("create guest") < world.when("create slow"));

    // `both` runs on `fast` and on `slow`. `slow` waits for `fast_guest`, so
    // `both` starts after `fast_guest`, although `fast` is there for each.
    let gate = Gate::new(1);
    let slow = Does {
        fetch: gate.waits(),
        ..brings(&["h"])
    };
    let fast_guest = Does {
        create: gate.comes(),
        ..Does::default()
    };
    let world = World::new([
        ("slow", slow),
        ("fast", brings(&["h"])),
        ("fast_guest", fast_guest),
    ]);
    let manifests = vec![
        on("both", &["fast.h", "slow.h"]),
        on("fast_guest", &["fast.h"]),
        on("fast", &["top.s"]),
        on("slow", &["top.s"]),
    ];
    assert_eq!(load_then(&world, 2, manifests, |_, e| e), none());
    assert!(world.when("create slow") < world.when("fetch both"));
}

/// Each fetch waits until all have started.
#[test]
fn without_a_host_plugin_all_fetches_overlap() {
    let gate = Gate::new(4);
    let meets = || {
        let gate = Arc::clone(&gate);
        let meet: Step = Box::new(move || {
            gate.come();
            gate.wait()
        });
        Does {
            fetch: Some(meet),
            ..Does::default()
        }
    };
    let world = World::new([
        ("a", meets()),
        ("b", meets()),
        ("c", meets()),
        ("d", meets()),
    ]);
    let manifests = ["a", "b", "c", "d"].map(|name| on(name, &["top.s"]));
    assert_eq!(errors(&world, manifests.into()), none());
}

/// A panic is the failure of its plugin, which the error names, and of the
/// plugins that run on it. The others load.
#[test]
fn a_panic_while_loading_does_not_hang() {
    let text: Step = Box::new(|| panic!("no luck"));
    let string: Step = Box::new(|| panic!("no luck {}", 7));
    let neither: Step = Box::new(|| std::panic::panic_any(7));
    let world = World::new([
        (
            "fetching",
            Does {
                fetch: Some(text),
                ..brings(&["h"])
            },
        ),
        (
            "creating",
            Does {
                create: Some(string),
                ..brings(&["h"])
            },
        ),
        (
            "odd",
            Does {
                create: Some(neither),
                ..Does::default()
            },
        ),
        ("fine", brings(&["h"])),
    ]);
    let manifests = || {
        vec![
            on("guest", &["creating.h"]),
            on("fetching", &["top.s"]),
            on("creating", &["top.s"]),
            on("odd", &["fine.h"]),
            on("fine_guest", &["fine.h"]),
            on("fine", &["top.s"]),
        ]
    };
    let panicked = |name: &str, text: &str| {
        format!("loading plugin \"{name}\" 1.0.0 (manifest {SRC}) panicked: {text}")
    };
    // With a pool of one thread, that thread has to go on after a panic.
    for threads in [1, 4] {
        let (errors, hooks) = load_then(&world, threads, manifests(), |f, e| (e, hooks(f)));
        assert_eq!(
            errors,
            [
                refused("guest", "creating.h"),
                panicked("fetching", "no luck"),
                panicked("creating", "no luck 7"),
                panicked("odd", "<non-string panic payload>"),
            ]
        );
        assert_eq!(hooks, ["fine_guest", "fine"]);
    }
}

/// No thread waits for a host: neither the only thread of the pool, nor a thread
/// outside of any pool.
#[test]
fn a_pool_of_one_thread_loads_guests() {
    let manifests = || {
        vec![
            on("guest", &["mid.h", "low.h"]),
            on("mid", &["low.h"]),
            on("low", &["top.s"]),
        ]
    };
    let world = World::new([("low", brings(&["h"])), ("mid", brings(&["h"]))]);
    let from_the_pool = load_then(&world, 1, manifests(), |f, e| {
        (rayon::current_thread_index(), hooks(f), e)
    });
    let all = ["guest", "mid", "low"].map(str::to_owned).to_vec();
    assert_eq!(from_the_pool, (Some(0), all.clone(), none()));

    // A thread outside of any pool uses the global pool of the process. So this
    // part runs only where each test has a process of its own.
    if std::env::var_os("NEXTEST").is_none() {
        eprintln!("skipped: a load from outside of any pool. Only `cargo nextest run` has it");
        return;
    }
    let one = rayon::ThreadPoolBuilder::new().num_threads(1);
    one.build_global().expect("nothing used the pool yet");
    let from_outside = in_time(move || {
        let mut f = engine(&world);
        let errors = load(&mut f, &world, manifests(), NotLoaded::default());
        let pool = (rayon::current_thread_index(), rayon::current_num_threads());
        (pool, hooks(&f), errors)
    });
    assert_eq!(from_outside, ((None, 1), all, none()));
}

/// A plugin that its host refuses is not downloaded and none of its code runs.
/// The host may refuse its `requires` or the kind of an entry.
#[test]
fn a_guest_is_not_fetched_before_its_host_agrees() {
    let world = World::new([("low", brings(&["h"]))]);
    let mut newer = on("newer", &["low.h"]);
    for entry in &mut newer.entries {
        entry.host.requires = json!(2);
    }
    let provider = manifest("kind", Some("low.h"), json!({"providers": "lib"}));
    let manifests = vec![
        newer,
        provider,
        on("fine", &["low.h"]),
        on("low", &["top.s"]),
    ];
    assert_eq!(
        errors(&world, manifests),
        [
            format!(
                "plugin \"newer\" 1.0.0 (manifest {SRC}) requires level 2; this heph provides 1. \
                 Upgrade heph"
            ),
            "plugin \"kind\" 1.0.0 (on host \"low.h\" of plugin \"low\" 1.0.0): entries.providers \
             runs on host \"low.h\", which provides only: functions, drivers, hooks, \
             cache_backends, hosts. Use another release of \"kind\" or of plugin \"low\"."
                .to_owned(),
        ]
    );
    assert_eq!(world.all("fetch"), ["low", "fine"]);
    assert!(world.when("create low") < world.when("fetch fine"));
}

/// Every reason for a missing host, in the words that a user reads.
#[test]
fn a_guest_without_its_host_says_why() {
    let needs = |host: &str| {
        format!("plugin \"x\" 1.0.0 (manifest {SRC}): entries.functions needs host \"{host}\"")
    };
    let unknown = |host: &str| format!("{}, which is not registered", needs(host));
    let newest = hplugin_abi::protocol::heph_hello("heph");
    let newest = newest.expect("its hello").max;
    let registered =
        format!("; registered hosts: core.native (protocol 1 to {newest}), top.s (level 1)");
    let registered = registered.as_str();
    let add = |name: &str| {
        format!(". Add the plugin \"{name}\" to .hephconfig, before or after this one")
    };
    // The cases that the manifests alone decide. The check that runs before a
    // plugin is added gives the same message.
    let world = World::new([
        ("wasm", brings(&["module", "pipe"])),
        ("was", brings(&["h"])),
    ]);
    let wasm = || on("wasm", &["top.s"]);
    let was = || on("was", &["top.s"]);
    let bare = || on("bare", &["top.s"]);
    let cases = [
        // The host's plugin is not configured.
        (
            on("x", &["wasm.module"]),
            vec![],
            unknown("wasm.module") + &add("wasm"),
        ),
        (
            with_url("x", "wasm.module", "https://h.example/v1/plugin-wasm.json"),
            vec![],
            unknown("wasm.module")
                + &add("wasm")
                + ": heph tool plugin add https://h.example/v1/plugin-wasm.json",
        ),
        // A url that a shell would split, and one with a secret.
        (
            with_url("x", "wasm.module", "https://h.example/it's;here"),
            vec![],
            unknown("wasm.module")
                + &add("wasm")
                + ": heph tool plugin add \"https://h.example/it's;here\"",
        ),
        (
            with_url(
                "x",
                "wasm.module",
                "https://me:secret@h.example/p.json?token=1",
            ),
            vec![],
            unknown("wasm.module")
                + &add("wasm")
                + ": heph tool plugin add https://h.example/p.json",
        ),
        // Not a url that could be added.
        (
            with_url("x", "wasm.module", "see the readme"),
            vec![],
            unknown("wasm.module") + &add("wasm"),
        ),
        // The host's plugin has no host, or only others.
        (
            on("x", &["bare.h"]),
            vec![bare()],
            needs("bare.h") + ", but plugin \"bare\" 1.0.0 provides no host",
        ),
        (
            on("x", &["plain.h"]),
            vec![],
            needs("plain.h") + ", but plugin \"plain\" provides no host",
        ),
        (
            on("x", &["wasm.modul"]),
            vec![wasm(), was()],
            needs("wasm.modul")
                + ", which plugin \"wasm\" does not provide; it provides wasm.module, wasm.pipe",
        ),
        // `was` is not `wasm`, although the names begin the same.
        (
            on("x", &["was.module"]),
            vec![wasm()],
            unknown("was.module") + &add("was"),
        ),
        // No plugin can have this name, so there is none to add.
        (
            on("x", &["core.module"]),
            vec![],
            unknown("core.module") + registered,
        ),
        (on("x", &["heph.x"]), vec![], unknown("heph.x") + registered),
        (
            on("x", &["plugin.x"]),
            vec![],
            unknown("plugin.x") + registered,
        ),
    ];
    for (x, others, want) in cases {
        for x_first in [true, false] {
            let mut manifests = others.clone();
            manifests.insert(if x_first { 0 } else { others.len() }, x.clone());
            assert_eq!(errors(&world, manifests), std::slice::from_ref(&want));
        }
        let added = load_then(&world, 4, others, move |f, errors| {
            assert_eq!(errors, none());
            let refused = f.engine.check_manifest_hosts(&x).expect_err("no host");
            format!("{refused:#}")
        });
        assert_eq!(added, want);
    }

    // The host's plugin is configured but fails, at any stage. When a guest is
    // refused, so is a plugin that runs on that guest.
    let world = World::new([
        (
            "fetching",
            Does {
                fetch: fails("no net"),
                ..brings(&["h"])
            },
        ),
        (
            "creating",
            Does {
                create: fails("no luck"),
                ..brings(&["h"])
            },
        ),
        ("naming", brings(&["not a name"])),
        ("claiming", brings(&["h"])),
        ("guest", brings(&["h"])),
    ]);
    for (bad, why) in [
        ("fetching", "no net".to_owned()),
        (
            "creating",
            format!("instantiating plugin \"creating\" (host top.s, manifest {SRC}): no luck"),
        ),
        (
            "naming",
            "plugin \"naming\" has a host with local name \"not a name\"; the local name of a \
             host must match `"
                .to_owned(),
        ),
        (
            "claiming",
            format!("registering the cache backends of plugin \"claiming\" 1.0.0 (manifest {SRC})"),
        ),
    ] {
        let manifests = vec![
            on("second", &["guest.h"]),
            on("guest", &[&format!("{bad}.h")]),
            claiming("first", "top.s"),
            claiming(bad, "top.s"),
        ];
        let (errors, hooks) = load_then(&world, 4, manifests, |f, e| (e, hooks(f)));
        let [second, guest, own] = &errors[..] else {
            panic!("{errors:#?}");
        };
        assert_eq!(*second, refused("second", "guest.h"));
        assert_eq!(*guest, refused("guest", &format!("{bad}.h")));
        assert!(own.starts_with(&why), "{own}");
        assert_eq!(hooks, ["first"]);
    }
}

/// A manifest that could not be read may be that of the host's plugin, so the
/// message does not say to add that plugin.
#[test]
fn a_host_may_be_of_a_plugin_that_was_not_read() {
    let world = World::new([]);
    let said = in_time(move || {
        let mut f = engine(&world);
        let mut gone = NotLoaded::default();
        let base = ManifestBase::Path("/gone.json".into());
        gone.unread(9, base, Path::new("/"), anyhow::anyhow!("no such file"));
        let guests = vec![on("x", &["wasm.module"]), on("y", &["core.module"])];
        load(&mut f, &world, guests, gone)
    });
    let [x, y, unread] = &said[..] else {
        panic!("{said:#?}");
    };
    assert!(
        x.ends_with(
            "which is not registered. The manifest of another plugin could not be read, and it may be \
             that of plugin \"wasm\": fix that first"
        ),
        "{x}"
    );
    assert!(y.ends_with("top.s (level 1)"), "{y}");
    assert_eq!(unread, "no such file");
}

/// The error of each plugin on a cycle names the shortest cycle that it is on.
#[test]
fn cycles_are_named() {
    let world = World::new([]);
    let m = |name: &str| format!("plugin \"{name}\" 1.0.0 (manifest {SRC})");
    // Two plugins on a cycle, and one that is not on it but runs on one of them.
    let two = vec![
        on("c", &["a.x"]),
        on("a", &["b.x"]),
        on("b", &["a.y"]),
        on("fine", &["top.s"]),
    ];
    let neither = "neither can be loaded first";
    assert_eq!(
        errors(&world, two),
        [
            refused("c", "a.x"),
            format!(
                "{} runs on \"b.x\", and plugin \"b\" runs on \"a.y\": {neither}",
                m("a")
            ),
            format!(
                "{} runs on \"a.y\", and plugin \"a\" runs on \"b.x\": {neither}",
                m("b")
            ),
        ]
    );
    assert_eq!(world.all("fetch"), ["fine"]);

    let three = vec![on("a", &["b.x"]), on("b", &["c.y"]), on("c", &["a.z"])];
    let none_first = "none of them can be loaded first";
    assert_eq!(
        errors(&world, three),
        [
            format!(
                "{} runs on \"b.x\", plugin \"b\" runs on \"c.y\", and plugin \"c\" runs on \
                 \"a.z\": {none_first}",
                m("a")
            ),
            format!(
                "{} runs on \"c.y\", plugin \"c\" runs on \"a.z\", and plugin \"a\" runs on \
                 \"b.x\": {none_first}",
                m("b")
            ),
            format!(
                "{} runs on \"a.z\", plugin \"a\" runs on \"b.x\", and plugin \"b\" runs on \
                 \"c.y\": {none_first}",
                m("c")
            ),
        ]
    );

    // `a` is on two cycles. Its error names the shorter one, although that one goes
    // through its second host.
    let both = vec![
        on("a", &["b.x", "c.x"]),
        on("b", &["d.x"]),
        on("c", &["a.x"]),
        on("d", &["a.x"]),
    ];
    let said = errors(&world, both);
    let short = format!(
        "{} runs on \"c.x\", and plugin \"c\" runs on \"a.x\": {neither}",
        m("a")
    );
    assert_eq!(said[0], short);
    assert!(
        said[1].contains("runs on \"d.x\"") && said[1].ends_with(none_first),
        "{said:#?}"
    );

    // A plugin's own error comes before the cycle. The other plugin is then told
    // that its host's plugin is not loaded, not that there is a cycle.
    let known = vec![on("a", &["b.x", "nobody.x"]), on("b", &["a.y"])];
    let said = errors(&world, known);
    assert!(said[0].contains("needs host \"nobody.x\""), "{said:#?}");
    assert_eq!(said[1..], [refused("b", "a.y")]);

    // A second config entry for `a` fails too, but the cycle stays the reason for
    // the first two.
    let twice = vec![on("a", &["b.x"]), on("b", &["a.y"]), on("a", &["b.x"])];
    let said = errors(&world, twice);
    assert!(
        said[0].ends_with(neither) && said[1].ends_with(neither),
        "{said:#?}"
    );
    assert!(said[2].contains("\"a\" is taken twice"), "{said:#?}");

    // A plugin that runs on its own host, alone or beside another host.
    let own = format!(
        "{} runs on its own host \"a.x\"; let its library provide the functions itself",
        m("a")
    );
    for hosts in [&["a.x"][..], &["top.s", "a.x"]] {
        assert_eq!(errors(&world, vec![on("a", hosts)]), [&*own]);
        let m = on("a", hosts);
        let added = load_then(&world, 4, vec![], move |f, _| {
            format!(
                "{:#}",
                f.engine.check_manifest_hosts(&m).expect_err("own host")
            )
        });
        assert_eq!(added, own);
    }
}

/// One load reports every failure, in the config's order. An engine that leaves
/// out failed plugins has all the others.
#[test]
fn all_failures_are_named_at_once() {
    let world = World::new([
        (
            "one",
            Does {
                create: fails("one broke"),
                ..brings(&["h"])
            },
        ),
        (
            "two",
            Does {
                fetch: fails("two broke"),
                ..brings(&["h"])
            },
        ),
        ("fine", brings(&["h"])),
    ]);
    let manifests = || {
        vec![
            on("one_guest", &["one.h"]),
            on("fine_guest", &["fine.h"]),
            on("two", &["top.s"]),
            on("fine", &["top.s"]),
            on("one", &["top.s"]),
            on("two_guest", &["two.h"]),
            on("lost", &["nobody.h"]),
        ]
    };
    let said = errors(&world, manifests());
    let [one_guest, two, one, two_guest, lost] = &said[..] else {
        panic!("{said:#?}");
    };
    assert_eq!(*one_guest, refused("one_guest", "one.h"));
    assert_eq!(two, "two broke");
    assert!(one.ends_with("one broke"), "{one}");
    assert_eq!(*two_guest, refused("two_guest", "two.h"));
    assert!(lost.contains("Add the plugin \"nobody\""), "{lost}");

    let (left_out, failed, hooks) = in_time(move || {
        let mut f = engine(&world);
        f.engine.leave_out_failed_plugins();
        assert_eq!(
            load(&mut f, &world, manifests(), NotLoaded::default()),
            none()
        );
        // Adding a plugin that runs on a left-out plugin says that this one is not
        // loaded.
        let refusal = f.engine.check_manifest_hosts(&on("new", &["one.h"]));
        assert_eq!(
            format!("{:#}", refusal.expect_err("no host")),
            refused("new", "one.h")
        );
        let left_out = f.engine.refused_plugins().iter().map(|p| p.name.clone());
        let failed = f.engine.failed_plugins().iter().map(|p| p.name.clone());
        (
            left_out.collect::<Vec<_>>(),
            failed.collect::<Vec<_>>(),
            hooks(&f),
        )
    });
    assert_eq!(left_out, ["one_guest", "two_guest"]);
    assert_eq!(failed, ["two", "one", "lost"]);
    assert_eq!(hooks, ["fine_guest", "fine"]);
}
