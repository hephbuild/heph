//! `core.native`: the engine's own host. It loads a plugin's library through
//! `plugin-runtime`, and is its only caller in heph, so there is no second way
//! to load a plugin (`tests/root/load_stable_gate.rs`). A
//! [`TreeHold`](super::TreeHold) holds the library for the plugin's life.

use std::path::Path;

use anyhow::Context as _;
use hplugin_abi::agree::Switches;

use super::{ComponentKind, HostedSource, PluginHost, RequiresError};
use crate::engine::engine::{PluginInit, PluginParts};

mod protocol_load;
#[cfg(any(test, feature = "test-support"))]
pub use protocol_load::linked_parts;
pub(crate) use protocol_load::{LibraryRequires, library_requires, protocol_switches};

/// The engine's `core.native` host. What a load needs is in the [`PluginInit`]
/// it is given, except for what the user holds back of this heph.
#[derive(Debug, Default)]
pub(crate) struct NativeHost {
    switches: Switches,
}

impl NativeHost {
    pub(super) fn new(switches: Switches) -> Self {
        Self { switches }
    }
}

impl PluginHost for NativeHost {
    fn check_requires(&self, _plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        // Left out by a `path:` manifest whose library could not be read
        // (`plugin_load::read_requires`): its load says why.
        if requires.is_null() {
            return Ok(());
        }
        // A later heph may add another form here, and this heph may read such a
        // manifest: the message says so. The older form, a version string, is
        // refused where a manifest is parsed.
        let shape = || {
            RequiresError::Misshapen(format!(
                "host.requires for {} must be an object like {{\"protocol\": [1, 1], \"needs\": \
                 []}}, with the lowest and the highest protocol number and the names of features, \
                 got {}. A manifest made for a newer heph may use a form this heph does not know; \
                 if so, upgrade heph",
                super::CORE_NATIVE,
                match requires.is_object() {
                    true => requires.to_string(),
                    false => crate::engine::plugin_manifest::describe_json(requires),
                }
            ))
        };
        let object = requires.as_object().ok_or_else(shape)?;
        protocol_load::check_requires(object, &self.switches).ok_or_else(shape)?
    }

    fn components(&self) -> &[ComponentKind] {
        ComponentKind::ALL
    }

    fn requires_summary(&self) -> String {
        protocol_load::speaks(&self.switches)
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        // Every entry on core.native names the same library, which the manifest
        // parser checks: one library is one plugin.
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
        protocol_load::load(init, &library, &source, self.switches.clone())
    }
}

/// What a built plugin library reports, for its author: what its
/// manifest's `core.native` `requires` is, and the component kinds it creates
/// (its manifest's `entries`), in kind order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NativeProbe {
    /// The object `{"protocol": [min, max], "needs": [..]}`.
    pub requires: serde_json::Value,
    pub kinds: Vec<&'static str>,
}

impl crate::engine::Engine {
    /// Loads `library` the way `core.native` does, with `options` as a
    /// `.hephconfig` entry's, and reports what it requires and its component kinds.
    /// The library's `create` runs; nothing is registered. `heph tool
    /// probe-native` (hidden) prints this for a plugin's author.
    ///
    /// The options exist for a library whose `create` refuses to run without
    /// one (the go plugin's required `gotool`). They never change the answer: a
    /// library whose kinds depend on its options cannot have a manifest,
    /// because a plugin must return exactly the kinds of its `entries`.
    pub fn probe_native_library(
        &self,
        library: &Path,
        options: crate::engine::config_yaml::Options,
    ) -> anyhow::Result<NativeProbe> {
        // No manifest names it yet, and a plugin's name has no `-`, as a
        // release's `plugin-go_linux_amd64.so` does.
        let stem = library.file_stem().unwrap_or_default().to_string_lossy();
        let mut name = stem.to_ascii_lowercase();
        name = name.replace(|c: char| !matches!(c, 'a'..='z' | '0'..='9'), "_");
        if !hplugin::function::is_valid_name_segment(&name) {
            name.insert(0, '_');
        }
        let init = self.plugin_init_payload(&name);
        let (requires, parts) = protocol_load::probe(&init, library, options)?;
        let kinds = parts.kinds().into_iter().map(ComponentKind::key);
        let kinds: Vec<&'static str> = kinds.collect();
        // A manifest needs at least one entry. A credential declaration is not
        // an entry kind: it only comes with a component.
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
        Ok(NativeProbe {
            requires: requires.to_json(),
            kinds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(requires: serde_json::Value) -> anyhow::Result<()> {
        NativeHost::default().check_requires("x", &requires)
    }

    /// A `requires` that is not the object is a shape error, typed so the engine
    /// words it as a manifest error. It may be a form that only a later heph
    /// reads, so the message names the upgrade.
    #[test]
    fn native_requires_wrong_type() {
        for (value, shown) in [
            (serde_json::json!(1), "the number 1"),
            (serde_json::json!("1.2"), "the string \"1.2\""),
            (serde_json::json!([]), "an array"),
            (serde_json::json!({"protocol": 1}), "{\"protocol\":1}"),
        ] {
            let err = check(value).unwrap_err();
            let shape = err
                .downcast_ref::<RequiresError>()
                .expect("a typed shape error");
            assert!(matches!(shape, RequiresError::Misshapen(_)));
            assert_eq!(
                shape.to_string(),
                format!(
                    "host.requires for core.native must be an object like {{\"protocol\": [1, 1], \
                     \"needs\": []}}, with the lowest and the highest protocol number and the \
                     names of features, got {shown}. A manifest made for a newer heph may use a \
                     form this heph does not know; if so, upgrade heph"
                )
            );
        }
    }
}
