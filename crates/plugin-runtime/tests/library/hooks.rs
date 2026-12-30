//! A plugin's hook: what it hears of a build, and its end.

use super::*;
use hcore::events::{BuildEvent, BuildEventKind};
use hplugin::hook::Hook;

/// The plugin's only hook, and the file it writes to. Nothing else of the plugin is kept.
fn hook() -> (Arc<dyn Hook>, tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().expect("heph's home");
    let file = home.path().join("heard");
    std::fs::write(&file, "").expect("the hook's file");
    let mut given = given("hooks", home.path());
    let path = file.to_str().expect("its path").to_owned();
    given.options.insert("file".to_owned(), path.into());
    let loaded = load(&library(), &given, Handle::current()).expect("a plugin");
    let [(name, hook)] = <[_; 1]>::try_from(loaded.hooks).ok().expect("one hook");
    assert_eq!(name, "tells");
    assert_eq!(hook.name(), "tells");
    (hook, home, file)
}

fn event(target: &str) -> BuildEvent {
    BuildEvent {
        at_unix_ms: 1,
        kind: BuildEventKind::LocalCacheHit {
            addr: format!("//a:{target}"),
        },
        fetch: None,
    }
}

fn heard(file: &Path) -> String {
    std::fs::read_to_string(file).expect("the hook's file")
}

async fn until(file: &Path, done: impl Fn(&str) -> bool) {
    let waits = async {
        while !done(&heard(file)) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let waited = tokio::time::timeout(LONG, waits).await;
    assert!(waited.is_ok(), "it has only {:?}", heard(file));
}

async fn ends(hook: &dyn Hook) {
    let drained = tokio::time::timeout(LONG, hook.drain()).await;
    drained.expect("it is drained");
}

/// The hook is busy with the first event while more come than fit in two requests. None of them waits
/// for it, and none is lost. heph lets go of the plugin after its hook's end, also while it has the
/// hook.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_hears_every_event_in_order_and_one_end() {
    let (hook, _home, file) = hook();
    let mut expected = "//a:blocks\n".to_owned();
    hook.on_event(&event("blocks"));
    until(&file, |heard| !heard.is_empty()).await;
    for number in 0..2500 {
        let name = format!("n{number}");
        hook.on_event(&event(&name));
        expected += &format!("//a:{name}\n");
    }
    // A request ends, and another one begins.
    hook.on_close();
    hook.on_event(&event("next"));
    hook.on_close();
    assert_eq!(heard(&file), "//a:blocks\n");
    let mut drained = hook.drain();
    assert!((&mut drained).now_or_never().is_none(), "it is still busy");
    hook.on_event(&event("late"));

    std::fs::write(file.with_extension("go"), "").expect("the sign to go on");
    let drained = tokio::time::timeout(LONG, drained).await;
    drained.expect("it is drained");
    expected += "//a:next\nclosed\ndrained\n";
    assert!(heard(&file).starts_with(&expected), "{}", heard(&file));
    ends(&*hook).await;
    expected += "gone\n";
    until(&file, |heard| heard == expected).await;
}

/// heph's targets run side by side, and each thread tells the hook by itself, the first event included.
/// All of it is one build for the hook: nothing is lost or comes twice, each thread's events keep their
/// order, and there is one end.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_many_threads_tell_hears_all_of_them() {
    const THREADS: usize = 8;
    const EVENTS: usize = 400;
    let (hook, _home, file) = hook();
    let begin = std::sync::Barrier::new(THREADS);
    std::thread::scope(|threads| {
        for thread in 0..THREADS {
            let (hook, begin) = (&hook, &begin);
            threads.spawn(move || {
                begin.wait();
                for number in 0..EVENTS {
                    hook.on_event(&event(&format!("{thread}-{number}")));
                }
            });
        }
    });
    ends(&*hook).await;
    until(&file, |heard| heard.ends_with("gone\n")).await;

    let heard = heard(&file);
    let (told, end) = heard.split_once("closed\n").expect("an end");
    assert_eq!(end, "drained\ngone\n");
    let mut of_thread = vec![Vec::new(); THREADS];
    for line in told.lines() {
        let event = line.strip_prefix("//a:").and_then(|it| it.split_once('-'));
        let (thread, number) = event.expect("a whole event");
        let thread: usize = thread.parse().expect("a thread");
        let number: usize = number.parse().expect("a number");
        of_thread[thread].push(number);
    }
    for (thread, numbers) in of_thread.iter().enumerate() {
        assert!(
            numbers.iter().copied().eq(0..EVENTS),
            "of thread {thread}: {numbers:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_heard_nothing_is_closed_too() {
    let (hook, _home, file) = hook();
    hook.on_close();
    ends(&*hook).await;
    assert!(heard(&file).starts_with("closed\ndrained\n"));
}

/// As when an engine goes and nobody waits for its hooks.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_hook_still_hears_the_rest_and_its_end() {
    let (hook, _home, file) = hook();
    hook.on_event(&event("one"));
    hook.on_event(&event("two"));
    drop(hook);
    let expected = "//a:one\n//a:two\nclosed\ndrained\ngone\n";
    until(&file, |heard| heard == expected).await;
}

/// heph goes on, says once whose hook it was, and has nothing more for it: neither the events after the
/// panic, nor the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_panics_hears_nothing_more() {
    listen();
    let (hook, _home, file) = hook();
    for name in ["one", "panics", "two"] {
        hook.on_event(&event(name));
    }
    until(&file, |heard| heard.ends_with("gone\n")).await;
    hook.on_event(&event("three"));
    ends(&*hook).await;
    assert_eq!(heard(&file), "//a:one\n//a:panics\ngone\n");

    let lines = lines("plugin_runtime::components::hook");
    let [(level, _, line)] = &*lines else {
        panic!("one line: {lines:?}");
    };
    assert_eq!(*level, Level::WARN);
    let says = "a plugin's hook failed, and hears nothing more of what heph does plugin=hooks \
                hook=tells error=plugin `hooks` panicked in hook `hooks.tells` during on_event: \
                a panic in a hook";
    assert!(line.starts_with(says), "{line}");
}
