//! `core.native`: the engine's own host. It `dlopen`s a plugin's library
//! through `plugin-stabby`'s `load_stable`, the one caller of it in heph
//! (I3; `tests/root/load_stable_gate.rs`), with the library held by its
//! [`TreeHold`](super::TreeHold) for the plugin's life.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;

use super::{ComponentKind, HostedSource, PluginHost, RequiresShapeError};
use crate::engine::engine::{PluginInit, PluginParts};

#[cfg(feature = "plugin-protocol")]
mod protocol_load;

/// The engine's `core.native` host. Stateless: everything a load needs is in
/// the [`PluginInit`] it is handed.
#[derive(Debug, Default)]
pub(crate) struct NativeHost;

/// How a `core.native` `requires` compares to this heph's plugin ABI.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AbiFit {
    /// Matches `^MIN_PLUGIN_ABI`, the predicate the load-time check uses.
    Accepted,
    /// Below `MIN_PLUGIN_ABI`.
    Older,
    /// A newer minor or another major than this heph's.
    Newer,
}

/// Judges a declared plugin ABI version with the load-time predicate
/// (`load_stable::accepted_plugin_abi`), so a manifest is refused before
/// download exactly when its library would be refused at `dlopen`.
pub(crate) fn abi_fit(declared: &semver::Version) -> anyhow::Result<AbiFit> {
    let req = hplugin_stabby::load_stable::accepted_plugin_abi()?;
    if req.matches(declared) {
        return Ok(AbiFit::Accepted);
    }
    let min =
        semver::Version::parse(hplugin_abi::MIN_PLUGIN_ABI).context("parsing MIN_PLUGIN_ABI")?;
    Ok(if *declared < min {
        AbiFit::Older
    } else {
        AbiFit::Newer
    })
}

impl PluginHost for NativeHost {
    fn check_requires(&self, _plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        // A later heph may add another form here (an object, say), and this
        // one is what reads that manifest first: the message says so.
        let shape = || {
            RequiresShapeError(format!(
                "host.requires for {} must be a version string like \"{}\", got {}. A manifest \
                 made for a newer heph may use a form this heph does not know; if so, upgrade \
                 heph",
                super::CORE_NATIVE,
                hplugin_abi::ABI_SEMVER,
                crate::engine::plugin_manifest::describe_json(requires)
            ))
        };
        let raw = requires.as_str().ok_or_else(shape)?;
        let declared = semver::Version::parse(raw).map_err(|_not_a_version| shape())?;
        match abi_fit(&declared)? {
            AbiFit::Accepted => Ok(()),
            AbiFit::Older => anyhow::bail!(
                "requires plugin ABI {declared}, built for an older plugin ABI; use a release \
                 made for this heph"
            ),
            AbiFit::Newer => anyhow::bail!(
                "requires plugin ABI {declared}; this heph provides {}. Upgrade heph",
                hplugin_abi::ABI_SEMVER
            ),
        }
    }

    fn components(&self) -> &[ComponentKind] {
        &ComponentKind::ALL
    }

    fn requires_summary(&self) -> String {
        "requires an ABI version".to_owned()
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        // Every entry on core.native names the same library (checked at parse,
        // D25): one library is one plugin.
        let entry = source
            .entries
            .first()
            .context("core.native was given no entry")?;
        let library = source.tree.path_of(&entry.path).with_context(|| {
            format!(
                "{} is not a fetched file of the plugin's tree",
                entry.path.as_str()
            )
        })?;
        #[cfg(feature = "plugin-protocol")]
        if let Some(parts) = protocol_load::load(init, &library, &source)? {
            return Ok(parts);
        }
        Ok(load_library(init, &library, source.options, Some(source.assets))?.0)
    }
}

/// `dlopen`s `library` and has it create its components, with `options` as
/// the `.hephconfig` entry's and `assets` answering its `ctx.asset`; returns
/// them and the ABI version it exports.
fn load_library(
    init: &PluginInit,
    library: &Path,
    options: crate::engine::config_yaml::Options,
    assets: Option<Arc<dyn hplugin_runtime::assets::HostAssets>>,
) -> anyhow::Result<(PluginParts, String)> {
    let hplugin_stabby::load_stable::LoadedComponents {
        provider,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        credential_decl,
        sources,
        cache_backends,
        hold,
        abi,
    } = hplugin_stabby::load_stable::load(
        library,
        &hplugin_abi::convert_stabby::CreateConfig::new(
            init.root.clone(),
            init.home.to_path_buf(),
            init.name.clone(),
            options,
        ),
        init.runtime.clone(),
        Arc::clone(&init.functions),
        assets,
    )
    .with_context(|| format!("load plugin library {}", library.display()))?;
    let mut parts = PluginParts {
        provider: provider.map(|p| Box::new(p) as Box<dyn crate::engine::provider::Provider>),
        functions,
        hooks: hooks
            .into_iter()
            .map(|(_, h)| Arc::new(h) as Arc<dyn crate::engine::hook::Hook>)
            .collect(),
        runners,
        // Registered exactly as a builtin's: the registry checks each
        // declaration, and every render against it.
        presenters,
        credential_decl,
        sources,
        // Each behind the host wrapper; dispatched by scheme exactly as a
        // builtin's.
        cache_backends,
        holds: hold.into_iter().map(|h| h as Arc<_>).collect(),
        ..Default::default()
    };
    for (_local, drv) in drivers {
        parts = parts.with_managed_driver(Box::new(drv));
    }
    Ok((parts, abi))
}

/// What a built plugin library reports, for release tooling: the plugin ABI
/// version it exports (its manifest's `core.native` `requires`) and the
/// component kinds it creates (its manifest's `entries`), in kind order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NativeProbe {
    pub abi: String,
    pub kinds: Vec<&'static str>,
}

impl crate::engine::Engine {
    /// Loads `library` the way `core.native` does, with `options` as a
    /// `.hephconfig` entry's, and reports its ABI version and component kinds.
    /// The library's `create` runs; nothing is registered. `heph tool
    /// probe-native` (hidden) prints this for `tools/pluginmanifest`.
    ///
    /// The options exist for a library whose `create` refuses to run without
    /// one (the go plugin's required `gotool`). A library whose kinds depend
    /// on its options cannot have a manifest (I14 holds a plugin to exactly
    /// its `entries`), so they never change the answer.
    pub fn probe_native_library(
        &self,
        library: &Path,
        options: crate::engine::config_yaml::Options,
    ) -> anyhow::Result<NativeProbe> {
        let name = library
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let init = self.plugin_init_payload(&name);
        let (parts, abi) = load_library(&init, library, options, None)?;
        let kinds: Vec<&'static str> = super::returned_kinds(&parts)
            .into_iter()
            .map(ComponentKind::key)
            .collect();
        // A manifest needs at least one entry, and a credential declaration
        // is no entries kind: it rides with a component.
        if kinds.is_empty() {
            anyhow::bail!(
                "plugin library {} returned no component{}; a manifest needs at least one entry",
                library.display(),
                if parts.credential_decl.is_empty() {
                    ""
                } else {
                    ", only a credential declaration"
                }
            );
        }
        Ok(NativeProbe { abi, kinds })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(requires: serde_json::Value) -> anyhow::Result<()> {
        NativeHost.check_requires("x", &requires)
    }

    /// `native_requires_satisfaction`: the spec's table, around this heph's
    /// own `ABI_SEMVER` and `MIN_PLUGIN_ABI`.
    #[test]
    fn native_requires_satisfaction() {
        let host = semver::Version::parse(hplugin_abi::ABI_SEMVER).expect("ABI_SEMVER");
        let min = semver::Version::parse(hplugin_abi::MIN_PLUGIN_ABI).expect("MIN_PLUGIN_ABI");

        // Equal to ABI_SEMVER: accepted.
        check(serde_json::json!(hplugin_abi::ABI_SEMVER)).expect("ABI_SEMVER");
        // At MIN_PLUGIN_ABI (an older patch or minor at or above it): accepted.
        check(serde_json::json!(min.to_string())).expect("MIN_PLUGIN_ABI");

        // Below MIN_PLUGIN_ABI: the older-release message.
        let older = if min.minor > 0 {
            semver::Version::new(min.major, min.minor - 1, 0)
        } else {
            semver::Version::new(0, 0, 1)
        };
        assert_eq!(
            check(serde_json::json!(older.to_string()))
                .unwrap_err()
                .to_string(),
            format!(
                "requires plugin ABI {older}, built for an older plugin ABI; use a release made \
                 for this heph"
            )
        );

        // A newer minor, and another major: upgrade heph.
        for newer in [
            semver::Version::new(host.major, host.minor + 1, 0),
            semver::Version::new(host.major + 1, 0, 0),
        ] {
            assert_eq!(
                check(serde_json::json!(newer.to_string()))
                    .unwrap_err()
                    .to_string(),
                format!("requires plugin ABI {newer}; this heph provides {host}. Upgrade heph"),
            );
        }
    }

    /// A `requires` that is not a version string is a shape error, typed so
    /// the engine words it as a manifest error. It may be a form a later heph
    /// introduced, an object for one, so the message names the upgrade.
    #[test]
    fn native_requires_wrong_type() {
        for (value, shown) in [
            (serde_json::json!(1), "the number 1"),
            (serde_json::json!("1.2"), "the string \"1.2\""),
            (serde_json::json!(null), "null"),
            (serde_json::json!([]), "an array"),
            (serde_json::json!({"protocol": [3, 12]}), "an object"),
        ] {
            let err = check(value).unwrap_err();
            let shape = err
                .downcast_ref::<RequiresShapeError>()
                .expect("a typed shape error");
            assert_eq!(
                shape.to_string(),
                format!(
                    "host.requires for core.native must be a version string like \"{}\", got \
                     {shown}. A manifest made for a newer heph may use a form this heph does not \
                     know; if so, upgrade heph",
                    hplugin_abi::ABI_SEMVER
                )
            );
        }
    }
}
