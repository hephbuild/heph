//! Several guests of one host, how a guest is refused, and how a guest dies. Both libraries are real: the
//! relay is `fixture/passes.rs`, and its guests are `fixture/plugin.rs`.

use super::drivers::until as until_it_ends_with;
use super::engine::{engine_with, made, target};
use super::features::{loaded_without, saying, saying_in};
use super::hooks::told_of_my_log;
use super::hosted::{
    Gone, Known, called, entries, hosts, known_as, provider_of, text, until_gone, whose,
};
use super::relayed::{on, relay, relay_by, through};
use super::runs::{Sink, ran_by, run_by, until};
use super::*;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::driver::RunOptions;
use plugin_abi::agree::{OffReason, Reason, Refused, Switches};
use plugin_abi::protocol::{features as f, heph_hello};
use plugin_runtime::components::host::RemoteHost;
use serde_json::{Value as Json, json};

/// What the relay says of a guest that has died.
const DEAD: &str = "the plugin has ended by itself; run heph again to start it again";

/// A host of the relay's plugin, and the names of its guests that are gone.
struct Host {
    host: Arc<RemoteHost>,
    _own: Loaded,
    gone: Gone,
}

impl Host {
    fn of(name: &str) -> Self {
        let (host, own) = relay(name, &Handle::current());
        Self {
            host: Arc::new(host),
            _own: own,
            gone: Gone::default(),
        }
    }

    /// Runs `library` as the plugin `name`. A function of its heph returns that name.
    fn runs(&self, library: &Path, name: &str, requires: &Json) -> anyhow::Result<Known> {
        let (load, all) = known_as(name, "", &self.gone);
        let loaded = on(&self.host, library, &load, requires, Handle::current())?;
        Ok((loaded, all))
    }

    fn guest(&self, name: &str) -> Known {
        self.runs(&library(), name, &json!(null)).expect("a guest")
    }

    fn mortal(&self, name: &str) -> Known {
        let mortal = self.runs(&library(), name, &json!({"mortal": true}));
        mortal.expect("a guest")
    }

    /// Makes the guest `name` end by itself, whatever it is doing.
    fn dies(&self, name: &str) {
        let told = self.host.check_requires(name, &json!({"dies": true}));
        told.expect("it is there");
    }
}

fn is_dead(why: &anyhow::Error) {
    assert!(format!("{why:#}").contains(DEAD), "{why:#}");
    assert!(!is_cancelled(why), "{why:#}");
}

/// The relay runs as a guest of itself, and an adapter as a guest of that one. Each has its own heph. A
/// host goes only after the guests that run on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_can_run_on_a_host() {
    let Host { host, _own, gone } = Host::of("passes");
    let on_it = |host: &RemoteHost, library: &Path, name: &str| {
        let (load, all) = known_as(name, "", &gone);
        let loaded = on(host, library, &load, &json!(null), Handle::current());
        (loaded.expect("a guest"), all)
    };
    let mut middle = on_it(&host, &built("relay_fixture"), "middle");
    let passes = middle.0.hosts.remove(0);
    assert_eq!(passes.full_name(), "middle.passes");
    let mut adapter = on_it(&passes, &library(), "hosts");
    let here = adapter.0.hosts.remove(0);
    let (load, all) = known_as("guest", "runs", &gone);
    let guest = here.guest(&load, &json!(1), &entries(), Handle::current());
    drop(load);
    let guest = (guest.expect("a guest"), all);

    assert_eq!(whose(&adapter).await, text("hosts"));
    drop((host, _own, middle, passes, adapter, here));
    assert_eq!(whose(&guest).await, text("guest"));
    let found = get(provider_of(&guest), "//a:thread").await;
    assert_eq!(says(&found.expect("a target")), Some("heph-plugin-worker"));
    until_gone(&gone, &[]).await;
    drop(guest);
    until_gone(&gone, &["guest", "hosts", "middle"]).await;
}

/// Whatever goes wrong, the error starts with the plugin whose fault it is. heph's root for the guest is
/// dropped, and the processes that the guest has started end. The host goes on.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_that_fails_leaves_nothing() {
    init_with_sink(Box::new(Supervisor));
    let host = Host::of("passes");
    let other = host.guest("other");
    let dir = tempfile::tempdir().expect("a directory");
    let left = dir.path().join("left");
    std::fs::write(&left, "").expect("a file");
    let wrong = |what: &str| json!({"wrong": what});
    let at_open = "plugin \"guest\" 1.2.3 (on host \"passes.passes\" of plugin \"passes\"): the host \
                   could not start it: ";
    let mut names = Vec::new();
    for (name, requires, starts, says) in [
        ("guest", wrong("fails"), at_open, "its host cannot start it"),
        ("guest", wrong("panics"), at_open, "a panic in open"),
        (
            "guest",
            wrong("refuses"),
            "plugin \"guest\"",
            "not this heph",
        ),
        (
            "guest",
            wrong("has_no_root"),
            at_open,
            "its host \"passes\" did not say who the plugin \"guest\" is: OpenReply.root is \
             missing, and the plugin's hello refuses nothing",
        ),
        (
            "guest",
            wrong("has_no_hello"),
            at_open,
            "\"passes\" did not say who the plugin \"guest\" is",
        ),
        (
            "guest",
            json!({"says": "!toaster"}),
            "plugin \"guest\"",
            "toaster",
        ),
        (
            "fails",
            json!(null),
            "starting the plugin \"fails\"",
            "no such option",
        ),
        (
            "panics",
            json!(null),
            "starting the plugin \"panics\"",
            "a panic in create",
        ),
        (
            "leaves_and_fails",
            json!(null),
            "starting the plugin",
            "it has left one",
        ),
    ] {
        let (mut load, _all) = known_as(name, "", &host.gone);
        let file = left.to_str().expect("a path");
        load.options.insert("file".to_owned(), file.into());
        let why = on(&host.host, &library(), &load, &requires, Handle::current());
        drop(load);
        let why = format!("{:#}", why.expect_err(name));
        assert!(why.starts_with(starts), "{name} {requires}: {why}");
        assert!(why.contains(says), "{name} {requires}: {why}");
        names.push(name);
        until_gone(&host.gone, &names).await;
    }
    until(&left, "ended").await;

    // This guest runs, but the engine refuses it, because another plugin has its cache scheme.
    let root = hcore::fsutil::tempdir().expect("a directory");
    let mut engine = Engine::new(Config::for_tests(root.path())).expect("an engine");
    let mut insert = |name: &str| {
        let (loaded, _all) = host.guest(name);
        let parts = PluginParts::default().with_cache_backends(loaded.cache_backends);
        engine.register_plugin(name, |_| Ok(parts))
    };
    insert("caches").expect("the first");
    let why = format!("{:#}", insert("open_caches").expect_err("the same scheme"));
    let says = "plugins \"caches\" and \"open_caches\" both provide the remote cache scheme `toy://`; \
                configure only one of them";
    assert!(why.ends_with(says), "{why}");
    names.push("open_caches");
    until_gone(&host.gone, &names).await;
    assert_eq!(whose(&other).await, text("other"));
}

/// `create` carries what heph has agreed on, and the guest compares that with its own result. So a guest
/// starts only if both hellos arrived unchanged. If the relay takes one feature out of either hello, the
/// guest refuses to start.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_changes_no_hello() {
    let host = Host::of("passes");
    let (relayed, _all) = host.guest("guest");
    let home = tempfile::tempdir().expect("a home");
    let itself = given("guest", home.path());
    let itself = plugin_runtime::load::load(&library(), &itself, Handle::current());
    let [relayed, itself] = [relayed, itself.expect("a plugin")].map(|it| {
        let connection = it.connection.expect("its connection");
        (connection.spoken, connection.on, connection.off)
    });
    assert_eq!(format!("{relayed:?}"), format!("{itself:?}"));

    for change in ["changes_the_guests", "changes_hephs"] {
        let why = host.runs(&library(), "guest", &json!({"wrong": change}));
        let why = format!("{:#}", why.expect_err(change));
        assert!(why.contains("agree"), "{change}: {why}");
    }
}

/// Host and guest each agree with heph on their own protocol number, and a guest hears what its own number
/// has. A host of number 1 withholds nothing of number 2 from the guest, and a host of the newest number adds
/// nothing. `true` means that the guest gets the id of a failed run's log, which is of number 2.
#[tokio::test(flavor = "multi_thread")]
async fn a_guests_number_is_not_its_hosts() {
    let heph = |max: Option<&str>| {
        let own = heph_hello("heph").expect("its hello");
        Switches::parse(max.map(AsRef::as_ref), None, &own).expect("switches")
    };
    let (relays, adapts, now) = ("passes", "hosts", None);
    let newest = heph_hello("heph").expect("its hello").max;
    for (host, of_host, of_guest, of_heph, numbers, id) in [
        (relays, "", "", now, (newest, newest), true),
        (relays, "older", "", now, (1, newest), true),
        (relays, "", "older", now, (newest, 1), false),
        (relays, "older", "older", now, (1, 1), false),
        (relays, "", "", Some("1"), (1, 1), false),
        // The adapter itself is the guest's side, so this test cannot make a guest of number 1.
        // `tests/guests.rs` makes one by hand.
        (adapts, "", "", now, (newest, newest), true),
        (adapts, "older", "", now, (1, newest), true),
        (adapts, "", "", Some("1"), (1, 1), false),
    ] {
        let at = format!("{host} {of_host:?}, guest {of_guest:?}, heph {of_heph:?}");
        let gone = Gone::default();
        let switches = heph(of_heph);
        let dir = tempfile::tempdir().expect("a directory");
        let file = dir.path().join("heard");
        std::fs::write(&file, "").expect("the hook's file");
        let known = |name: &str| {
            let (mut load, all) = known_as(name, "runs", &gone);
            load.switches = switches.clone();
            let path = file.to_str().expect("its path").to_owned();
            load.options.insert("file".to_owned(), path.into());
            (load, all)
        };
        let runtime = Handle::current();
        let (own, guest, _all) = if host == relays {
            let relay = || relay_by(host, &switches, &runtime);
            let (host, own) = saying_in(&built("relay_fixture"), of_host, relay).expect(&at);
            let (load, all) = known("hooks");
            let says = json!({"says": of_guest});
            (own, on(&host, &library(), &load, &says, runtime), all)
        } else {
            let own = saying(of_host, || {
                load(&library(), &known(host).0, runtime.clone())
            });
            let mut own = own.expect(&at).expect(&at);
            let (load, all) = known("guest");
            let guest = own.hosts[0].guest(&load, &json!(1), &entries(), runtime);
            own.hosts.clear();
            (own, guest, all)
        };
        let mut guest = guest.expect(&at);
        let picked = |it: &Loaded| it.connection.as_ref().expect(&at).spoken.picked;
        assert_eq!((picked(&own), picked(&guest)), numbers, "{at}");

        let (_, hook) = guest.hooks.remove(0);
        let told = told_of_my_log(&*hook, &file, &dir.path().join("log.txt")).await;
        assert_eq!(told.fill_id.as_deref(), id.then_some("mine"), "{at}");
        // The hook writes to its file until it is gone, so wait before the directory is deleted.
        drop((hook, guest, own));
        until_it_ends_with(&file, "gone\n").await;
    }
}

fn driver_of((loaded, _): &Known) -> &dyn ManagedDriver {
    &*loaded.drivers.first().expect("one driver").1
}

/// A guest dies in the middle of a provider's call, between two pages of its list, in a run, and while heph
/// takes the output of a run. heph gets back the objects that it lent to the guest, and the processes that
/// the guest has started end. Another guest of the same library notices nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_guest_fails_alone() {
    init_with_sink(Box::new(Supervisor));
    let host = Host::of("passes");
    let other = host.guest("other");
    let dir = tempfile::tempdir().expect("a directory");
    let token = StdCancellationToken::new();

    let guest = host.mortal("guest");
    let provider = provider_of(&guest);
    let by_guest = Left::by(provider, "leaves", &dir.path().join("guest")).await;
    let by_other = Left::by(provider_of(&other), "leaves", &dir.path().join("other")).await;
    let (request, heard) = heard("//a:begins");
    // The list has no end, and heph takes one page after the other.
    let (hears, listed) = channel();
    let list = list(provider, "endless_1024", Arc::new(Hears(hears)), &token);
    let call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:begun"));
    let dies = async {
        let begun = loop {
            // A blocking receive would hang: the same task also asks for the pages.
            match listed.try_recv() {
                Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(1)).await,
                begun => break begun,
            }
        };
        assert_eq!(begun.as_deref(), Ok("//endless_1024:1025"));
        host.dies("guest");
    };
    let all = futures::future::join3(list, call, dies);
    let (list, answer, ()) = tokio::time::timeout(LONG, all).await.expect("both end");
    // The items that arrived before the death come first.
    let mut list = list.expect("its first page");
    is_dead(&list.find_map(Result::err).expect("it has no end"));
    let Err(GetError::Other(why)) = answer else {
        panic!("it is dead");
    };
    is_dead(&why);
    for heard in [heard, listed] {
        assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
    }
    let Err(GetError::Other(why)) = get(provider, "//a:thread").await else {
        panic!("it stays dead");
    };
    is_dead(&why);
    until_gone(&host.gone, &["guest"]).await;
    by_guest.ends().await;
    by_other.lives().await;
    assert_eq!(whose(&other).await, text("other"));

    // In the second case heph is taking the output of the run, and keeps all of it.
    for (target, stuck) in [("//a:stops", false), ("//a:waits_for_its_output", true)] {
        let runs = host.mortal("drives");
        let file = dir.path().join(format!("stuck {stuck}"));
        std::fs::write(&file, "").expect("a file");
        let asked = Arc::new(tokio::sync::Notify::new());
        let (open, opens) = tokio::sync::oneshot::channel();
        let mut stdout = Sink::default();
        stdout.stuck = stuck.then(|| asked.clone());
        stdout.opens = Some(opens);
        let mut stderr = Sink::default();
        let (options, sinks) = (RunOptions::default(), (&mut stdout, &mut stderr));
        let driver = driver_of(&runs);
        let run = run_by(driver, options, target, Some(&file), "x", &token, sinks);
        let dies = async {
            match stuck {
                true => asked.notified().await,
                false => until(&file, "begun").await,
            }
            host.dies("drives");
            open.send(()).expect("the sink is there");
        };
        let ended = tokio::time::timeout(LONG, futures::future::join(run, dies)).await;
        is_dead(&ended.expect("it ends").0.map(drop).expect_err(target));
        assert_eq!(stdout.written.ends_with(b"out"), stuck);
        is_dead(&ran_by(driver).await.map(drop).expect_err("it is dead"));
    }
    ran_by(driver_of(&host.guest("drives")))
        .await
        .expect("a run");
}

/// heph caches nothing of a run whose driver has died. The next heph runs the target again, on another
/// guest.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_of_a_dead_guest_is_not_cached() {
    let host = Host::of("passes");
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let ran = dir.path().join("ran");
    std::fs::write(&ran, "").expect("a file");
    let file = ran.to_str().expect("a path");
    let engine = |requires: Json| {
        let options = [("says", "the text"), ("needs", ""), ("file", file)];
        // The run of `//a:stops` does not end by itself.
        let targets = ["//a:stops", "//a:t", "//a:prints"].map(|addr| target(addr, &options));
        let engine = || engine_with(dir.path(), targets.into(), &["makes"], Vec::new());
        through(&host.host, &requires, engine)
    };
    for noted in ["stops ", "stops stops "] {
        let engine = engine(json!({"mortal": true}));
        let dies = async {
            until(&ran, noted).await;
            host.dies("makes");
        };
        let (ended, ()) = futures::join!(made(engine.clone(), "//a:stops"), dies);
        is_dead(&ended.expect_err("it is dead"));
        is_dead(&made(engine, "//a:t").await.expect_err("it stays dead"));
    }
    let built = made(engine(json!(null)), "//a:t").await;
    assert_eq!(built.expect("a build"), "the text");
    let notes = || std::fs::read_to_string(&ran).expect("a file");
    assert_eq!(notes(), "stops stops t ");

    // The same holds for a driver that dies while heph takes its output. The next run of the same target
    // ends.
    std::fs::write(&ran, "").expect("a file");
    let dying = engine(json!({"mortal": true}));
    let dies = async {
        until(&ran, "prints printed ").await;
        host.dies("makes");
    };
    let (ended, ()) = futures::join!(made(dying, "//a:prints"), dies);
    is_dead(&ended.expect_err("it is dead"));
    // The second build finds the output in the cache.
    for _ in 0..2 {
        let built = made(engine(json!(null)), "//a:prints").await;
        assert_eq!(built.expect("a build"), "the text");
        assert_eq!(notes(), "prints printed prints ");
    }
}

/// The cancel comes from a thread without a runtime. The run hears of it, and of whether a timeout caused
/// it, and stops itself. The guest's next run works.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_reaches_a_relayed_run() {
    let host = Host::of("passes");
    let guest = host.guest("drives");
    let dir = tempfile::tempdir().expect("a directory");
    for timed_out in [false, true] {
        let file = dir.path().join(format!("{timed_out}"));
        std::fs::write(&file, "").expect("a file");
        let token = StdCancellationToken::new();
        let (mut stdout, mut stderr) = (Sink::default(), Sink::default());
        let (options, sinks) = (RunOptions::default(), (&mut stdout, &mut stderr));
        let run = run_by(
            driver_of(&guest),
            options,
            "//a:stops",
            Some(&file),
            "x",
            &token,
            sinks,
        );
        let stops = async {
            until(&file, "begun").await;
            let token = token.clone();
            let told = std::thread::spawn(move || {
                match timed_out {
                    true => token.cancel_timed_out(),
                    false => token.cancel(),
                }
                // A second cancel changes nothing.
                token.cancel();
            });
            told.join().expect("no panic");
        };
        let ended = tokio::time::timeout(LONG, futures::future::join(run, stops)).await;
        let why = ended.expect("it ends").0.map(drop).expect_err("a stop");
        assert!(is_cancelled(&why), "{why:#}");
        let said = format!("timed out: {timed_out}");
        assert!(format!("{why:#}").contains(&said), "{why:#}");
        assert!(!format!("{why:#}").contains("on host"), "{why:#}");
    }
    ran_by(driver_of(&guest)).await.expect("the next run");
}

/// The guest's future is dropped, and heph gets back the object that it lent to the guest. The connection
/// stays open.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_ends_in_the_guest() {
    let host = Host::of("passes");
    let guest = host.guest("guest");
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("ticks");
    std::fs::write(&file, "").expect("a file");
    let (request, heard) = heard(&format!("//a:ticks@file={}", file.display()));
    let token = StdCancellationToken::new();
    let mut call = Box::pin(provider_of(&guest).get(request, &token));
    tokio::select! {
        _ = &mut call => panic!("it does not end"),
        () = until_it_ends_with(&file, ".") => {}
    }
    drop(call);
    until_it_ends_with(&file, "end").await;
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("dropped"));
    assert_eq!(whose(&guest).await, text("guest"));
}

/// Two guests that run at once each keep their own options, log lines and started processes. Secrets are
/// cut out of the log lines.
#[tokio::test(flavor = "multi_thread")]
async fn guests_keep_their_own() {
    init_with_sink(Box::new(Supervisor));
    listen();
    logs::add_log_redaction("a credential", [SECRET]);
    let host = Host::of("passes");
    let dir = tempfile::tempdir().expect("a directory");
    let guest = |name: &str| {
        let (mut load, all) = known_as(name, "", &host.gone);
        let own = format!("the option of {name}");
        load.options.insert("own".to_owned(), own.into());
        let loaded = on(
            &host.host,
            &library(),
            &load,
            &json!(null),
            Handle::current(),
        );
        (loaded.expect("a guest"), all)
    };
    let guests = [("one", guest("one")), ("two", guest("two"))];
    let mut left = Vec::new();
    for (name, guest) in &guests {
        let provider = provider_of(guest);
        let found = get(provider, "//a:built_from").await.expect("a target");
        let built_from = says(&found).expect("its text");
        for (other, _) in &guests {
            let has = built_from.contains(&format!("the option of {other}"));
            assert_eq!(has, name == other, "{built_from}");
        }
        assert_eq!(whose(guest).await, text(name));
        let says = format!("//a:says@of=\"{name} has {SECRET}\"");
        get(provider, &says).await.expect("a target");
        let said = format!("{name} has ");
        let of_it = lines("host_fixture").into_iter();
        let of_it = of_it.filter(|(_, _, line)| line.contains(&said));
        assert_eq!(of_it.count(), 1, "{name}");
        left.push(Left::by(provider, "leaves", &dir.path().join(name)).await);
    }
    log_hides();
    let [(_, one), (_, two)] = guests;
    drop(one);
    left[0].ends().await;
    left[1].lives().await;
    until_gone(&host.gone, &["one"]).await;
    assert_eq!(whose(&two).await, text("two"));
    drop(two);
    left[1].ends().await;
}

/// This works on both kinds of host. A barrier makes the ten opens start together.
#[tokio::test(flavor = "multi_thread")]
async fn ten_guests_open_at_once() {
    let relay = Host::of("passes");
    let (here, _own) = hosts(&relay.gone);
    let runtime = Handle::current();
    for adapter in [false, true] {
        let gate = std::sync::Barrier::new(10);
        let open = |nth: usize| {
            let _on = runtime.enter();
            let name = format!("guest_{nth}");
            gate.wait();
            if !adapter {
                return relay.guest(&name);
            }
            let (load, all) = known_as(&name, "runs", &relay.gone);
            let guest = here.guest(&load, &json!(1), &entries(), Handle::current());
            (guest.expect("a guest"), all)
        };
        let guests: Vec<Known> = tokio::task::block_in_place(|| {
            std::thread::scope(|scope| {
                let all: Vec<_> = (0..10).map(|nth| scope.spawn(move || open(nth))).collect();
                all.into_iter().map(|it| it.join().expect("one")).collect()
            })
        });
        for (nth, guest) in guests.iter().enumerate() {
            assert_eq!(whose(guest).await, text(&format!("guest_{nth}")));
            let seven = called(guest, "echoes", vec![Value::Int(7)]).await;
            assert_eq!(seven, Value::Int(7));
        }
    }
}

/// The variable with the home that both processes share. [`two_hephs_have_the_same_guest`] sets it for the
/// processes that it starts.
const HOME: &str = "HEPH_LIBRARY_SHARED_HOME";

/// Two processes open the same guests at the same time, as two hephs in one workspace do. They share the
/// directory where each plugin keeps its state. Each works while the other is there.
#[test]
fn two_hephs_have_the_same_guest() {
    if let Some(home) = std::env::var_os(HOME) {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        return runtime.block_on(one_of_two(home.as_ref()));
    }
    let home = tempfile::tempdir().expect("a home");
    let exe = std::env::current_exe().expect("this binary");
    let mut both = [(); 2].map(|()| {
        let mut one = Command::new(&exe);
        one.args(["--exact", "guests::two_hephs_have_the_same_guest"]);
        one.arg("--nocapture").env(HOME, home.path());
        let one = one.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut one = one.spawn().expect("a process");
        let says = BufReader::new(one.stdout.take().expect("its output")).lines();
        (one, says)
    });
    for step in ["READY", "OPENED", "WORKED"] {
        for (_, says) in &mut both {
            let mut says = says.map(|line| line.expect("a line"));
            assert!(says.any(|line| line.ends_with(step)), "{step}");
        }
        // Each process goes on only once both have reached this step.
        for (one, _) in &mut both {
            let mut goes_on = one.stdin.as_ref().expect("its input");
            goes_on.write_all(b"\n").expect("it is there");
        }
    }
    for (mut one, says) in both {
        says.for_each(drop);
        assert!(one.wait().expect("its end").success());
    }
}

async fn one_of_two(home: &Path) {
    let step = |done: &str| {
        println!("{done}");
        let read = std::io::stdin().read_line(&mut String::new());
        assert_eq!(read.expect("a line"), 1);
    };
    step("READY");
    let gone = Gone::default();
    let shared = |name: &str, code: &str| {
        let (load, all) = known_as(name, code, &gone);
        let home = home.to_owned();
        (Load { home, ..load }, all)
    };
    let relay = Host::of("passes");
    let (given, all) = shared("relayed", "");
    let relayed = on(
        &relay.host,
        &library(),
        &given,
        &json!(null),
        Handle::current(),
    );
    let relayed = (relayed.expect("a guest"), all);
    let (given, _all) = shared("hosts", "");
    let mut own = load(&library(), &given, Handle::current()).expect("the host");
    let (given, all) = shared("adapted", "runs");
    let adapted = own.hosts.remove(0);
    let adapted = adapted.guest(&given, &json!(1), &entries(), Handle::current());
    let adapted = (adapted.expect("a guest"), all);
    step("OPENED");
    for (guest, name) in [(&relayed, "relayed"), (&adapted, "adapted")] {
        assert_eq!(whose(guest).await, text(name));
    }
    step("WORKED");
}

/// The host `bare` carries no feature. A guest that does not need the feature runs there, and hears that it
/// is off. A guest that needs the feature is refused, and runs on another host.
#[tokio::test(flavor = "multi_thread")]
async fn a_need_the_host_does_not_carry_refuses_the_guest() {
    let need = f::RUN_ATTACHED.name;
    let needs = json!({"says": format!("!{need}")});
    let bare = Host::of("bare");
    let why = bare
        .runs(&library(), "guest", &needs)
        .expect_err("no guest");
    let refused = why.downcast_ref::<Refused>().expect("typed");
    assert_eq!(refused.reason, Reason::HostLacksFeature, "{refused:?}");
    let why = &refused.message;
    for part in ["plugin \"guest\" 1.2.3", need, "passes.bare"] {
        assert!(why.contains(part), "{why}");
    }
    until_gone(&bare.gone, &["guest"]).await;

    let without = bare.guest("guest");
    let connection = without.0.connection.as_ref().expect("its connection");
    let off = connection.off.iter().find(|off| off.name == need);
    assert_eq!(off.map(|off| off.reason), Some(OffReason::Host));
    assert_eq!(whose(&without).await, text("guest"));
    let passes = Host::of("passes");
    passes.runs(&library(), "guest", &needs).expect("a guest");
}

/// The plugin still has its other components, and none of its hosts is made.
#[tokio::test(flavor = "multi_thread")]
async fn the_kind_host_can_be_off() {
    let left_out = saying(&format!("-{}", f::HOST.name), || loaded("hosts"));
    let left_out = left_out.expect("a library").expect("a plugin");
    assert_eq!(left_out.off, [(&f::HOST, OffReason::LeftOut)]);
    assert!(left_out.hosts.is_empty());
    let found = get(&only(left_out), "//a:thread").await;
    found.expect("a target");

    // The plugin provides this kind, and heph can hold back only the features that heph provides.
    let why = loaded_without("hosts", f::HOST.name).map(drop);
    let why = format!("{:#}", why.expect_err("no such switch"));
    let says = "HEPH_PROTOCOL_WITHOUT names \"host\", which is not a feature this heph provides";
    assert!(why.starts_with(says), "{why}");
}
