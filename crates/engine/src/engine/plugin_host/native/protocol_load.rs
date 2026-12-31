//! A plugin's library over heph's plugin protocol: the one caller of
//! `plugin_runtime`'s loader in heph (`tests/root/load_stable_gate.rs`).

use std::path::Path;
use std::sync::Once;

use hplugin_abi::agree::{Hello, Switch, Switches};
use hplugin_abi::protocol::{Requires, features, heph_hello};
use hplugin_runtime::load::{self, Load, LoadError, Loaded, Reason};
use hplugin_runtime::requires;

use crate::engine::config_yaml::Options;
use crate::engine::engine::{PluginInit, PluginParts};
use crate::engine::plugin_host::{CORE_NATIVE, HostedEntry, HostedSource};
use crate::engine::plugin_manifest::Platform;

/// The parts of the plugin in `library`, which sees this heph without what
/// `switches` hold back.
pub(super) fn load(
    init: &PluginInit,
    library: &Path,
    source: &HostedSource,
    switches: Switches,
) -> anyhow::Result<PluginParts> {
    let load = Load::hosted(init, source, switches);
    let declared = source.requires.as_object().and_then(Requires::parse);
    let runtime = init.runtime.clone();
    let loaded = load::load_declared(library, &load, declared.as_ref(), runtime)?;
    parts(&init.name, &source.entries, loaded)
}

/// What the library requires and the parts of its plugin, for a manifest that
/// is yet to be written. This ignores what the user holds back of this heph,
/// because the manifest is for every heph.
pub(super) fn probe(
    init: &PluginInit,
    library: &Path,
    options: Options,
) -> anyhow::Result<(Requires, PluginParts)> {
    let load = Load::of(init, options, Switches::default());
    // First, because its refusals are those of a plugin that is loaded.
    let loaded = load::load(library, &load, init.runtime.clone())?;
    let requires = load::required(library)?;
    Ok((requires, parts(&init.name, &[], loaded)?))
}

/// What `pack` finds out about a library without making its plugin.
pub(crate) enum LibraryRequires {
    /// The library says this.
    Says(Requires),
    /// This machine cannot open it: why, and where to try.
    NotOpened { why: String, pack_on: String },
}

/// What the library at `library` requires. A library that is not a plugin this
/// heph could load is an error, on every machine.
pub(crate) fn library_requires(library: &Path) -> anyhow::Result<LibraryRequires> {
    let why = match load::required(library) {
        Ok(requires) => return Ok(LibraryRequires::Says(requires)),
        Err(why) => why,
    };
    let reason = why.downcast_ref::<LoadError>().map(|why| &why.reason);
    let pack_on = match reason {
        Some(Reason::BuiltBefore) => anyhow::bail!(
            "the library {} was built before heph's plugin protocol. Rebuild it, then pack again",
            library.display()
        ),
        Some(Reason::OtherPlatform { built_for }) => built_for.join(" or "),
        Some(Reason::System(_)) => format!("a {} machine that can load it", Platform::host()),
        _ => return Err(why.context("reading what the library requires")),
    };
    let why = why.to_string();
    Ok(LibraryRequires::NotOpened { why, pack_on })
}

/// Whether this heph has what an object `requires` asks for, checked before the
/// library is fetched. `None` if the object does not have the right form.
pub(super) fn check_requires(
    requires: &serde_json::Map<String, serde_json::Value>,
    switches: &Switches,
) -> Option<anyhow::Result<()>> {
    let requires = Requires::parse(requires)?;
    Some(requires::check(&requires, switches))
}

/// The numbers that this heph speaks without what `switches` hold back:
/// `protocol 1`, `protocol 1 to 3`.
pub(super) fn speaks(switches: &Switches) -> String {
    match heph_hello("heph").map(|full| switches.apply(&full, features::ALL)) {
        Ok(Hello { min, max, .. }) if min < max => format!("protocol {min} to {max}"),
        Ok(Hello { max, .. }) => format!("protocol {max}"),
        // Every load of a plugin fails for the same reason, and says it.
        Err(_) => "heph's plugin protocol".to_owned(),
    }
}

/// What a plugin's author holds back of this heph, to try the plugin against an
/// older one. If anything is held back, heph warns of it once. A wrong value is
/// an error that names its variable.
pub(crate) fn protocol_switches() -> anyhow::Result<Switches> {
    static SAID: Once = Once::new();
    let [max, without] =
        [Switch::Max, Switch::Without].map(|switch| std::env::var_os(switch.var()));
    if max.is_none() && without.is_none() {
        return Ok(Switches::default());
    }
    let switches = Switches::parse(max.as_deref(), without.as_deref(), &heph_hello("heph")?)?;
    SAID.call_once(|| {
        for warning in switches.warnings() {
            tracing::warn!("{warning}");
        }
    });
    Ok(switches)
}

/// For `plugin-testkit`: the parts of a plugin that is linked in. No manifest
/// lists what it should have, so nothing is said of a kind that is left out.
#[cfg(any(test, feature = "test-support"))]
pub fn linked_parts(plugin: &str, loaded: Loaded) -> anyhow::Result<PluginParts> {
    parts(plugin, &[], loaded)
}

fn parts(plugin: &str, entries: &[HostedEntry], loaded: Loaded) -> anyhow::Result<PluginParts> {
    PluginParts::of_loaded(plugin, CORE_NATIVE, None, entries, loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::plugin_host::ComponentKind;
    use hplugin_abi::agree::OffReason;
    use hplugin_abi::feature::{Class, Feature};
    use hplugin_runtime::load::why_off;

    fn feature(kind: ComponentKind) -> &'static Feature {
        kind.feature()
    }

    /// The error of `engine` for a lookup of the plugin `toy`'s component of
    /// `kind`, none of which is there. `None` if the kind has no lookup.
    fn asked(engine: &crate::engine::Engine, kind: ComponentKind) -> Option<anyhow::Error> {
        let runner = || {
            let json = r#"{"version": 1, "fingerprint": "f", "runner": "its", "config": {}}"#;
            hexecrunner::config::RunnerConfig::parse(json.as_bytes(), "//a:r")
                .expect("a runner.json")
        };
        match kind {
            ComponentKind::Providers | ComponentKind::Hooks | ComponentKind::Hosts => None,
            ComponentKind::Drivers => Some(engine.driver_not_found("toy.it")),
            ComponentKind::Functions => engine.functions.resolve("toy", "it").map(drop).err(),
            ComponentKind::Runners => engine.exec_runners.validate("//a:r", &runner()).err(),
            ComponentKind::Presenters => {
                let presenter = engine.presenter("toy.it").map(drop);
                presenter.map_err(Into::into).err()
            }
            ComponentKind::Sources => Some(engine.no_source("toy.it")),
            ComponentKind::CacheBackends => {
                let missing = engine
                    .remote_caches
                    .cache_backends
                    .missing("c", "toy".into());
                Some(missing.into())
            }
        }
    }

    /// The result of `f` and its warnings, one per line.
    fn warnings<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::io::{Read as _, Seek as _};
        let mut log = tempfile::tempfile().expect("a file");
        let writer = log.try_clone().expect("the same file");
        // With a second subscriber, tracing does not ask only the first one that
        // saw a callsite.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let guard = hcore::blocking::set_default(
            &tracing_subscriber::fmt()
                .with_writer(std::sync::Mutex::new(writer))
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish()
                .into(),
        );
        let done = f();
        drop(guard);
        let mut text = String::new();
        log.rewind().expect("the file's start");
        log.read_to_string(&mut text).expect("its text");
        (done, text)
    }

    /// A lookup of any other kind does not give this reason.
    #[test]
    fn a_kind_that_is_off_says_why_to_whoever_asks() {
        let of_kind = ComponentKind::ALL.iter().copied();
        for off in of_kind.filter(|kind| *kind != ComponentKind::Providers) {
            let dir = tempfile::tempdir().expect("tempdir");
            let _rt = crate::engine::test_rt_enter();
            let config = crate::engine::Config::for_tests(dir.path());
            let mut engine = crate::engine::Engine::new(config).expect("an engine");
            let loaded = Loaded {
                off: vec![(feature(off), OffReason::LeftOut)],
                ..Loaded::default()
            };
            let entries: Vec<_> = ComponentKind::ALL.iter().copied().map(entry).collect();
            let (parts, warned) = warnings(|| parts("toy", &entries, loaded));
            let parts = parts.expect("the plugin without them");
            let line = format!(
                " the plugin is loaded without them: {} plugin=\"toy\" kind={off}\n",
                why_off(feature(off), OffReason::LeftOut)
            );
            assert!(warned.ends_with(&line), "{warned:?} has no {line:?}");
            assert_eq!(warned.lines().count(), 1, "{warned}");
            engine.register_plugin("toy", |_| Ok(parts)).expect("toy");
            let why = why_off(feature(off), OffReason::LeftOut);
            for &kind in ComponentKind::ALL {
                let Some(said) = asked(&engine, kind).map(|why| format!("{why:#}")) else {
                    continue;
                };
                assert_eq!(
                    said.contains(&why),
                    kind == off,
                    "{kind} without {off}: {said}"
                );
                let without = format!(
                    "plugin `toy` is loaded without its {}: ",
                    kind.key().replace('_', " ")
                );
                assert_eq!(said.contains(&without), kind == off, "{said}");
            }
        }
    }

    /// For a kind that heph holds back, the plugin already warns
    /// (`a_kind_that_heph_lacks_is_left_out_and_told` in `plugin-runtime`). So
    /// heph does not warn again, but it keeps the reason for a later lookup.
    #[test]
    fn what_was_told_is_not_told_again() {
        let kind = ComponentKind::Drivers;
        let of = feature(kind);
        for (reason, lines) in [(OffReason::Switch(Switch::Max), 0), (OffReason::Host, 1)] {
            let at = format!("{reason:?}");
            let loaded = Loaded {
                off: vec![(of, reason)],
                ..Loaded::default()
            };
            let (parts, warned) = warnings(|| parts("toy", &[entry(kind)], loaded));
            assert_eq!(warned.lines().count(), lines, "{at}: {warned}");
            let left_out = parts.expect("the plugin without them").left_out;
            assert_eq!(left_out, [(kind, why_off(of, reason))], "{at}");
        }
    }

    fn entry(kind: ComponentKind) -> HostedEntry {
        HostedEntry {
            kind,
            path: crate::engine::plugin_manifest::PluginPath::parse("lib").expect("a path"),
        }
    }

    /// For each kind that is off and that the manifest lists, the reason says
    /// which side lacks it. A kind that the manifest does not list is not
    /// reported.
    #[test]
    fn a_kind_that_is_listed_and_off_is_left_out() {
        let mut of = Vec::new();
        for &kind in ComponentKind::ALL {
            let off = feature(kind);
            of.push(off.name);
            let without = |kinds: &[ComponentKind]| {
                let entries: Vec<_> = kinds.iter().copied().map(entry).collect();
                let loaded = Loaded {
                    off: vec![(off, OffReason::LeftOut)],
                    ..Loaded::default()
                };
                let parts = parts("toy", &entries, loaded);
                parts
                    .map(|parts| parts.left_out)
                    .map_err(|why| why.to_string())
            };
            let others = ComponentKind::ALL.iter().copied().filter(|of| *of != kind);
            let others: Vec<_> = others.collect();
            assert_eq!(without(&others), Ok(Vec::new()), "{kind}");
            let why = format!(
                "the plugin was built without `{}`: {}; install a newer release of the plugin",
                off.name, off.effect
            );
            let expected = match kind {
                ComponentKind::Providers => Err(format!("its manifest lists {kind}: {why}")),
                _ => Ok(vec![(kind, why)]),
            };
            assert_eq!(without(ComponentKind::ALL), expected);
        }
        // Each kind of the interface is one of them.
        let kinds = features::ALL.iter().filter(|f| f.class == Class::Kind);
        let mut kinds: Vec<_> = kinds.map(|f| f.name).collect();
        of.sort_unstable();
        kinds.sort_unstable();
        assert_eq!(of, kinds);
    }
}
