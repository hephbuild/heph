//! What happens where one side does not have a feature.

use super::*;
use plugin_abi::agree::{OffReason, Switch, Switches};
use plugin_abi::protocol::{features as f, heph_hello};

/// What a heph holds back: names with one comma between them, or nothing.
pub(super) fn without(names: &str) -> anyhow::Result<Switches> {
    let names = (!names.is_empty()).then_some(names.as_ref());
    Ok(Switches::parse(None, names, &heph_hello("heph")?)?)
}

/// The plugin `name`, by a heph that holds back `names`.
pub(super) fn loaded_without(name: &str, names: &str) -> anyhow::Result<Loaded> {
    let home = tempfile::tempdir()?;
    let mut given = given(name, home.path());
    given.switches = without(names)?;
    load(&library(), &given, Handle::current())
}

/// `f`, with every plugin that it loads on this thread saying a hello that is changed by `edits`, as
/// `fixture/says.rs` reads them.
pub(super) fn saying<T>(edits: &str, f: impl FnOnce() -> T) -> anyhow::Result<T> {
    saying_in(&library(), edits, f)
}

/// [`saying`], for the plugins of `copy`, a copy of the library: it has statics of its own.
pub(super) fn saying_in<T>(copy: &Path, edits: &str, f: impl FnOnce() -> T) -> anyhow::Result<T> {
    type Says = unsafe extern "C" fn(*const u8, usize);
    // SAFETY: it is the library that `load` opens, which does nothing as it is opened.
    let fixture = unsafe { libloading::Library::new(copy) }?;
    // SAFETY: `fixture/says.rs` has it with this signature.
    let says = unsafe { fixture.get::<Says>(b"host_fixture_says") }?;
    let say = |edits: &str| {
        // SAFETY: the bytes of a text, with their length.
        unsafe { says(edits.as_ptr(), edits.len()) }
        super::relayed::SAYS.set(edits.to_owned());
    };
    say(edits);
    let done = f();
    // This thread may load one again.
    say("");
    Ok(done)
}

fn loaded_saying(name: &str, edits: &str) -> anyhow::Result<Loaded> {
    saying(edits, || loaded(name))?
}

/// Before it does anything with it, and each by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_asks_what_heph_has() {
    let asked = async |without: &str| {
        let provider = only(loaded_without("asks_what_heph_has", without).expect("a plugin"));
        let found = get(&provider, "//a:built_from").await.expect("a target");
        says(&found).expect("its text").to_owned()
    };
    let all = [
        "artifact.local_path",
        "failure.log_id",
        "plugin.assets",
        "run.attached",
    ];
    for without in ["", all[0], all[1], all[2], all[3], &all.join(",")] {
        let there = all.iter().filter(|name| !without.contains(**name));
        let there: std::collections::BTreeSet<_> = there.collect();
        let expected = all.map(|name| format!("{name}: {}", there.contains(&name)));
        assert_eq!(
            asked(without).await,
            format!("{}, {there:?}", expected.join(", "))
        );
    }
}

/// By `open` where heph gives no path: a path that arrives after all leads nowhere there, and what
/// `open` would give is of no use where there is one.
#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_is_the_same_without_its_path() {
    use super::outputs::{built, in_a_file, one};
    let dir = tempfile::tempdir().expect("a directory");
    let read = async |without: &str, content| {
        let provider = only(loaded_without("fixture", without).expect("a plugin"));
        let (request, _heard) = built("//a:reads", one(content));
        let token = StdCancellationToken::new();
        let found = provider.get(request, &token).await.expect("a target");
        says(&found).expect("its text").to_owned()
    };
    let (by_path, by_open) = in_a_file(200_000, dir.path());
    let by_path = read("", by_path).await;
    let by_open = read("artifact.local_path", by_open).await;
    let entries = "a/big false 200000 200000";
    assert!(by_open.contains(entries), "{by_open}");
    // Only a file can be read from any place.
    assert_eq!(by_path, format!("{by_open}, and seekable, {entries}"));
}

/// What the part `target` of the kit says of the plugin `name`.
pub(super) fn told(target: &str, name: &str) -> Vec<(Level, String)> {
    let of = format!(r#"plugin="{name}""#);
    let lines = lines(target).into_iter();
    let lines = lines.filter(|(_, _, line)| line.contains(&of));
    // heph adds the target as a field of its own.
    let own = format!(" plugin={target}");
    let lines = lines.map(|(level, _, line)| (level, line.replace(&own, "")));
    lines.collect()
}

/// Whoever asks about a loaded plugin is told what is off and why, whichever side it is that lacks it.
/// An ability that a component does without is not off: no upgrade helps there.
#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_plugin_tells_what_its_connection_is_like() {
    let connection = |loaded: anyhow::Result<Loaded>| {
        let connection = loaded.expect("a plugin").connection;
        connection.expect("what is between the two")
    };
    let heph = heph_hello("heph").expect("heph's hello");

    let good = connection(loaded_without("drives", ""));
    assert_eq!(good.spoken.picked, heph.max);
    assert_eq!(good.spoken.heph, (heph.min, heph.max));
    assert_eq!(good.off, []);
    assert!(good.on.is_sorted(), "{:?}", good.on);
    assert_eq!(good.on.len(), f::ALL.len());

    let without_one = connection(loaded_without("obtains", ""));
    assert_eq!(without_one.off, []);
    let [lacked] = without_one.not_implemented.as_slice() else {
        panic!("one ability: {:?}", without_one.not_implemented);
    };
    assert_eq!(lacked.feature, &f::CREDENTIAL_SOURCE_SIGN_IN);
    let [source] = lacked.components.as_slice() else {
        panic!("one source: {lacked:?}");
    };
    assert!(source.starts_with("obtains"), "{source}");

    let (held_back, left_out) = (&f::ARTIFACT_LOCAL_PATH, &f::HOOK);
    for (feature, limited, reason) in [
        (
            held_back,
            loaded_without("drives", held_back.name),
            OffReason::Switch(Switch::Without),
        ),
        (
            left_out,
            loaded_saying("drives", &format!("-{}", left_out.name)),
            OffReason::LeftOut,
        ),
    ] {
        let name = feature.name;
        let limited = connection(limited);
        let [off] = limited.off.as_slice() else {
            panic!("one feature is off: {:?}", limited.off);
        };
        assert_eq!((off.name.as_str(), off.reason), (name, reason));
        assert_eq!((off.side, off.effect), (feature.side, Some(feature.effect)));
        assert!(!limited.on.iter().any(|on| on == name));
        assert_eq!(limited.on.len() + 1, good.on.len());
    }
}

/// What the kit says of the plugin `name` as it leaves something out.
fn left_out(name: &str) -> Vec<(Level, String)> {
    told("plugin_sdk::serve::components", name)
}

/// Its author's code is not asked what it is: each of these would panic, which stops the plugin or is
/// an error in the log. The plugin takes the kind out of its own hello, which to it is the same as a
/// heph that lacks it.
#[tokio::test(flavor = "multi_thread")]
async fn a_kind_that_heph_lacks_is_left_out_and_told() {
    listen();
    for (name, component, kind, level) in [
        (
            "driver_panics_in_declaration",
            "it",
            &f::DRIVER,
            Level::WARN,
        ),
        (
            "runner_panics_in_declaration",
            "it",
            &f::RUNNER,
            Level::WARN,
        ),
        (
            "source_panics_in_declaration",
            "it",
            &f::CREDENTIAL_SOURCE,
            Level::WARN,
        ),
        (
            "presenter_panics_in_declaration",
            "it",
            &f::CREDENTIAL_PRESENTER,
            Level::WARN,
        ),
        (
            "backend_panics_in_declaration",
            "it",
            &f::CACHE_BACKEND,
            Level::WARN,
        ),
        ("hook_panics_in_name", "", &f::HOOK, Level::INFO),
        ("hook_panics_in_drop", "it", &f::HOOK, Level::INFO),
    ] {
        let loaded = loaded_saying(name, &format!("-{}", kind.name)).expect("a plugin");
        assert_eq!(loaded.off, [(kind, OffReason::LeftOut)]);
        let components = (loaded.drivers.len(), loaded.presenters.len());
        assert_eq!(components, (0, 0), "{name}");
        assert_eq!((loaded.cache_backends.len(), loaded.hooks.len()), (0, 0));
        assert_eq!((loaded.runners.len(), loaded.sources.len()), (0, 0));

        let component = match component {
            "" => format!("one of {name}"),
            component => format!("{name}.{component}"),
        };
        let (of, effect) = (kind.name, kind.effect);
        let line = format!(
            r#"left out: this heph does not have `{of}`: {effect}; upgrade heph plugin="{name}" component="{component}" kind="{of}""#
        );
        let mut told = vec![(level, line)];
        if name.ends_with("drop") {
            let line = format!(
                r#"it panicked as it was let go plugin="{name}" component="{component}" panic="a panic in its drop""#
            );
            told.push((Level::WARN, line));
        }
        assert_eq!(left_out(name), told);
        assert_eq!(self::told("plugin_sdk::serve::runtime", name), []);
    }

    // What heph can use of it stays, and each that it can't is told.
    let loaded = loaded_saying("fixture", "-function").expect("a plugin");
    assert!(loaded.functions.is_empty());
    let functions = left_out("fixture").into_iter();
    let functions = functions.filter(|(level, line)| {
        *level == Level::INFO && line.contains("this heph does not have `function`")
    });
    assert_eq!(functions.count(), 6);
    let found = get(&only(loaded), "//a:thread").await;
    found.expect("a target");
}

/// It speaks a number that this heph does not, and has things that nobody here has heard of. That it
/// has no hooks shows that heph read this hello and no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_plugin_agrees_on_what_both_have() {
    let newer = "newer,+toaster,+kettle.whistle,-hook";
    let newer = loaded_saying("fixture", newer).expect("a plugin");
    assert_eq!(newer.off, [(&f::HOOK, OffReason::LeftOut)]);
    let functions = |loaded: &Loaded| -> Vec<String> {
        let functions = loaded.functions.iter();
        functions.map(|function| function.name.clone()).collect()
    };
    let same = loaded("fixture").expect("a plugin");
    assert_eq!(same.off, []);
    assert_eq!(functions(&newer), functions(&same));
    let found = get(&only(newer), "//a:thread").await.expect("a target");
    assert_eq!(says(&found), Some("heph-plugin-worker"));
}

/// A plugin that cannot do without what number 2 has, and a heph that ends at 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_needs_a_later_number_is_refused_by_an_older_heph() {
    let of_heph = |max: Option<&str>| {
        let home = tempfile::tempdir().expect("heph's home");
        let mut given = given("fixture", home.path());
        let own = heph_hello("heph").expect("its hello");
        given.switches = Switches::parse(max.map(AsRef::as_ref), None, &own).expect("switches");
        let load = || load(&library(), &given, Handle::current()).map(drop);
        saying("!failure.log_id", load).expect("the library")
    };
    of_heph(None).expect("a plugin");
    let refused = format!("{:#}", of_heph(Some("1")).expect_err("no plugin"));
    let why = r#"needs "failure.log_id", which HEPH_PROTOCOL_MAX turns off. Unset it."#;
    assert!(refused.contains(why), "{refused}");
}

/// Once heph's own lowest number has gone up, which it has not: it is told to say so here.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_ends_below_what_heph_needs_is_refused() {
    let by_heph_from = |min: u32, edits: &str| {
        let home = tempfile::tempdir().expect("heph's home");
        let mut given = given("fixture", home.path());
        given.switches = Switches::default().needing(min);
        let load = || load(&library(), &given, Handle::current()).map(drop);
        saying(edits, load).expect("the library")
    };
    assert_eq!(heph_hello("heph").expect("its hello").min, 1);
    by_heph_from(1, "older").expect("a plugin at 1, by this heph");
    by_heph_from(2, "").expect("a plugin at 2");
    let refused = by_heph_from(2, "older").expect_err("no plugin");
    let refused = format!("{refused:#}");
    // Of one that runs on a host, the host is said in between.
    assert!(refused.starts_with("plugin \"fixture\" "), "{refused}");
    let why = " speaks up to protocol 1; this heph needs 2 or newer. Install a newer release of \
               \"fixture\".";
    assert!(refused.ends_with(why), "{refused}");
}

/// Unlike one that only has them.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_needs_what_no_heph_has_is_refused() {
    let refused = loaded_saying("fixture", "newer,!toaster").expect_err("no plugin");
    let refused = format!("{refused:#}");
    assert!(
        refused.contains("toaster") && refused.contains("heph"),
        "{refused}"
    );
}
