//! A plugin's library over heph's plugin protocol: the one caller of
//! `plugin_host`'s loader in heph (`tests/root/load_stable_gate.rs`).

use std::path::Path;
use std::sync::{Arc, Once};

use anyhow::ensure;
use hplugin_abi::agree::{OffReason, Switch, Switches};
use hplugin_abi::feature::{Fallback, Feature};
use hplugin_abi::protocol::{Requires, features, heph_hello};
use hplugin_host::load::{self, Load, LoadError, Loaded, Reason, why_off};
use hplugin_host::requires;

use crate::engine::config_yaml::Options;
use crate::engine::engine::{PluginDriver, PluginInit, PluginParts};
use crate::engine::plugin_host::{CORE_NATIVE, ComponentKind, HostedEntry, HostedSource};
use crate::engine::plugin_manifest::Platform;
use crate::engine::provider::Provider;

/// The parts of the plugin in `library`, which sees this heph without what
/// `switches` hold back.
pub(super) fn load(
    init: &PluginInit,
    library: &Path,
    source: &HostedSource,
    switches: Switches,
) -> anyhow::Result<PluginParts> {
    let load = Load {
        version: Some(source.version.clone()),
        manifest: Some(source.manifest.clone()),
        assets: Some(Arc::clone(&source.assets)),
        ..settings(init, switches, source.options.clone())
    };
    let declared = source.requires.as_object().and_then(Requires::parse);
    let runtime = init.runtime.clone();
    let loaded = load::load_declared(library, &load, declared.as_ref(), runtime)?;
    parts(&init.name, &source.entries, loaded)
}

/// What a plugin is told, but for what its manifest says of it.
fn settings(init: &PluginInit, switches: Switches, options: Options) -> Load {
    Load {
        switches,
        name: init.name.clone(),
        version: None,
        manifest: None,
        options,
        workspace_root: init.root.clone(),
        home: init.home.to_path_buf(),
        skip_dirs: init.skip_dirs.clone(),
        skip_globs: init.skip_globs.clone(),
        functions: Arc::clone(&init.functions),
        assets: None,
    }
}

/// What the library requires and the parts of its plugin, for a manifest that
/// is yet to be written. What the user holds back of this heph is not: the
/// manifest is for every heph.
pub(super) fn probe(
    init: &PluginInit,
    library: &Path,
    options: Options,
) -> anyhow::Result<(Requires, PluginParts)> {
    let load = settings(init, Switches::default(), options);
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

/// What the library at `library` requires. What is no plugin that this heph
/// could load is an error, wherever it runs.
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

/// Whether this heph has what an object `requires` asks for, before the library
/// is there. `None`: it is not written as one.
pub(super) fn check_requires(
    requires: &serde_json::Map<String, serde_json::Value>,
    switches: &Switches,
) -> Option<anyhow::Result<()>> {
    let requires = Requires::parse(requires)?;
    Some(requires::check(&requires, switches))
}

/// What a plugin's author holds back of this heph, to try the plugin against an
/// older one. While something is, heph says so, once. A value that is wrong is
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

/// The feature of the protocol that a component of `kind` is.
fn feature(kind: ComponentKind) -> &'static Feature {
    match kind {
        ComponentKind::Providers => &features::PROVIDER,
        ComponentKind::Drivers => &features::DRIVER,
        ComponentKind::Functions => &features::FUNCTION,
        ComponentKind::Hooks => &features::HOOK,
        ComponentKind::Runners => &features::RUNNER,
        ComponentKind::Presenters => &features::CREDENTIAL_PRESENTER,
        ComponentKind::Sources => &features::CREDENTIAL_SOURCE,
        ComponentKind::CacheBackends => &features::CACHE_BACKEND,
    }
}

/// For `plugin-testkit`: the parts of a plugin that is linked in. No manifest
/// lists what it should have, so nothing is said of a kind that is left out.
#[cfg(any(test, feature = "test-support"))]
pub fn linked_parts(plugin: &str, loaded: Loaded) -> anyhow::Result<PluginParts> {
    parts(plugin, &[], loaded)
}

/// In the order in which the plugin gives them. A kind
/// that the manifest's `entries` list and this connection has not is left out,
/// with a warning if nobody has said so yet. Without its provider a plugin is not loaded: users don't
/// name one, so nobody would see that it is gone.
fn parts(plugin: &str, entries: &[HostedEntry], loaded: Loaded) -> anyhow::Result<PluginParts> {
    // Every field by its name, so that a new kind is not lost here.
    let Loaded {
        provider,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        mut credentials,
        sources,
        cache_backends,
        // `load` has warned about them.
        skipped,
        off,
        connection,
        hold,
    } = loaded;
    let mut left_out = Vec::new();
    for kind in entries.iter().map(|entry| entry.kind) {
        let mut off = off.iter();
        let Some(&(off, reason)) = off.find(|(off, _)| *off == feature(kind)) else {
            continue;
        };
        let why = why_off(off, reason);
        ensure!(
            off.fallback != Fallback::Refuse,
            "its manifest lists {kind}: {why}"
        );
        // One line for one thing. What heph holds back the plugin tells itself,
        // each component by its name, as it does to a heph that lacks the kind.
        let told = matches!(reason, OffReason::Switch(_))
            || skipped.iter().any(|skipped| skipped.kind == off);
        if !told {
            tracing::warn!(plugin, %kind, "the plugin is loaded without them: {why}");
        }
        if kind == ComponentKind::Functions {
            // Its functions mint the tokens.
            credentials.id_token_providers.clear();
        }
        left_out.push((kind, why));
    }
    Ok(PluginParts {
        provider: provider.map(|p| Box::new(p) as Box<dyn Provider>),
        drivers: drivers
            .into_iter()
            .map(|(_local, driver)| PluginDriver::Managed(driver))
            .collect(),
        functions,
        hooks: hooks.into_iter().map(|(_local, hook)| hook).collect(),
        runners,
        presenters,
        credential_decl: credentials,
        sources,
        cache_backends,
        // A plugin from a manifest can have none.
        hosts: Vec::new(),
        // Dropped any earlier, it kills what the plugin has started.
        holds: vec![Arc::new(hold)],
        left_out,
        connections: connection
            .map(|connection| (CORE_NATIVE.to_owned(), connection))
            .into_iter()
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin_abi::feature::Class;
    use hplugin_host::load::Skipped;

    /// What `engine` says to whoever asks it for the plugin `toy`'s component of
    /// `kind`, none of which is there. `None`: nobody can ask.
    fn asked(engine: &crate::engine::Engine, kind: ComponentKind) -> Option<anyhow::Error> {
        let runner = || {
            let json = r#"{"version": 1, "fingerprint": "f", "runner": "its", "config": {}}"#;
            hexecrunner::config::RunnerConfig::parse(json.as_bytes(), "//a:r")
                .expect("a runner.json")
        };
        match kind {
            ComponentKind::Providers | ComponentKind::Hooks => None,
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

    /// What `f` warns of, a line each.
    fn warnings<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::io::{Read as _, Seek as _};
        let mut log = tempfile::tempfile().expect("a file");
        let writer = log.try_clone().expect("the same file");
        // A second one keeps tracing from asking only the first that saw a
        // callsite.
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

    /// And to nobody else: neither of another kind, nor without a kind left out.
    #[test]
    fn a_kind_that_is_off_says_why_to_whoever_asks() {
        let of_kind = ComponentKind::ALL.into_iter();
        for off in of_kind.filter(|kind| *kind != ComponentKind::Providers) {
            let dir = tempfile::tempdir().expect("tempdir");
            let _rt = crate::engine::test_rt_enter();
            let config = crate::engine::Config::for_tests(dir.path());
            let mut engine = crate::engine::Engine::new(config).expect("an engine");
            let loaded = Loaded {
                off: vec![(feature(off), OffReason::LeftOut)],
                ..Loaded::default()
            };
            let (parts, warned) = warnings(|| parts("toy", &ComponentKind::ALL.map(entry), loaded));
            let parts = parts.expect("the plugin without them");
            let line = format!(
                " the plugin is loaded without them: {} plugin=\"toy\" kind={off}\n",
                why_off(feature(off), OffReason::LeftOut)
            );
            assert!(warned.ends_with(&line), "{warned:?} has no {line:?}");
            assert_eq!(warned.lines().count(), 1, "{warned}");
            engine.register_plugin("toy", |_| Ok(parts)).expect("toy");
            let why = why_off(feature(off), OffReason::LeftOut);
            for kind in ComponentKind::ALL {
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

    /// By the plugin, for what heph holds back
    /// (`a_kind_that_heph_lacks_is_left_out_and_told` in `plugin-host`), and by
    /// the loader, for what it had to skip. Whoever names one still reads why.
    #[test]
    fn what_was_told_is_not_told_again() {
        let kind = ComponentKind::Drivers;
        let of = feature(kind);
        let skipped = |kind| Skipped {
            name: "it".to_owned(),
            kind,
        };
        for (reason, skipped, lines) in [
            (OffReason::Switch(Switch::Max), vec![], 0),
            (OffReason::Host, vec![skipped(of)], 0),
            // Of the drivers nobody has said anything.
            (OffReason::Host, vec![skipped(&features::RUNNER)], 1),
            (OffReason::Host, vec![], 1),
        ] {
            let at = format!("{reason:?}, {skipped:?}");
            let loaded = Loaded {
                off: vec![(of, reason)],
                skipped,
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

    /// Which side lacks the kind is kept for each that the manifest lists, and
    /// a kind that it does not list is nobody's loss.
    #[test]
    fn a_kind_that_is_listed_and_off_is_left_out() {
        let mut of = Vec::new();
        for kind in ComponentKind::ALL {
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
            let others = ComponentKind::ALL.into_iter().filter(|of| *of != kind);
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
            assert_eq!(without(&ComponentKind::ALL), expected);
        }
        // Each kind of the interface is one of them.
        let kinds = features::ALL.iter().filter(|f| f.class == Class::Kind);
        let mut kinds: Vec<_> = kinds.map(|f| f.name).collect();
        of.sort_unstable();
        kinds.sort_unstable();
        assert_eq!(of, kinds);
    }
}
