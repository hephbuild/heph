//! A host that answers for its guests ([`Adapter`]).

use crate::{ComponentKind, ComponentParts, Components, Guest};
use anyhow::{Context as _, ensure};
use hplugin::function::{NAME_RULE, is_valid_name_segment};
use plugin_abi::limits::HOST_REQUIRES_SUMMARY_MAX_BYTES;
use std::sync::Arc;

/// A host that turns the files of a plugin, its guest, into components.
///
/// A plugin's manifest names the host that it runs on as `<plugin>.<name>`. One plugin can have
/// several hosts, each with a name of its own.
///
/// Keep guests apart: none may reach a file, an option or a secret of another one through the host.
/// heph cannot see whether you do.
pub trait Adapter: Send + Sync {
    /// Asked once, when the host is loaded.
    fn info(&self) -> AdapterInfo;

    /// Whether the host can run `plugin`, whose manifest says `requires` in its `host`. It is asked
    /// before `plugin` is downloaded.
    ///
    /// The host decides the form of `requires`. A new release of the host must still accept what an
    /// earlier one accepted. heph puts `requires` in no key: if what it selects can change an output,
    /// the guest's driver must put it in the def hash.
    fn check_requires(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
    ) -> Result<(), RequiresError>;

    /// Makes the components of one guest. An error says why the guest is not loaded, and does not
    /// affect any other guest.
    ///
    /// The call has a thread of its own and may block it. There is no tokio runtime on that thread.
    fn start(&self, guest: Guest) -> anyhow::Result<Components>;
}

/// What an [`Adapter`] says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct AdapterInfo {
    pub name: String,
    pub kinds: Vec<ComponentKind>,
    pub requires_summary: String,
}

impl AdapterInfo {
    /// - `name`: the host's name within its plugin.
    /// - `kinds`: the kinds of component that a guest can have. Not [`ComponentKind::Hosts`]: an
    ///   adapter cannot run a plugin that has hosts itself.
    /// - `requires_summary`: what the host takes in `requires`, for a message to users: `API level 1`.
    pub fn new(
        name: impl Into<String>,
        kinds: &[ComponentKind],
        requires_summary: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            kinds: kinds.to_vec(),
            requires_summary: requires_summary.into(),
        }
    }
}

/// Why a host cannot run a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum RequiresError {
    /// The host cannot do what the plugin asks for. The text goes on after the plugin's name:
    /// `requires text.lines API level 2; this host has 1`.
    Unmet(String),
    /// `requires` is not in the host's form. The text is a sentence of its own:
    /// `host.requires for text.lines must be a number`.
    Misshapen(String),
}

impl std::fmt::Display for RequiresError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unmet(why) | Self::Misshapen(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for RequiresError {}

/// Fails if `requires_summary` is so long that heph would refuse the host. For heph's own crates.
#[doc(hidden)]
pub fn check_summary(requires_summary: &str) -> anyhow::Result<()> {
    let len = requires_summary.len();
    ensure!(
        len <= HOST_REQUIRES_SUMMARY_MAX_BYTES,
        "what it says that it takes in `requires` has {len} bytes, over the limit of \
         {HOST_REQUIRES_SUMMARY_MAX_BYTES}"
    );
    Ok(())
}

/// The checks that every host must pass, an adapter or a relay.
pub(crate) fn check(name: &str, requires_summary: &str) -> anyhow::Result<()> {
    ensure!(
        is_valid_name_segment(name),
        "the host's name {name:?} is not {NAME_RULE}"
    );
    check_summary(requires_summary).with_context(|| format!("the host `{name}`"))
}

/// An [`Adapter`] as heph and the SDK use it, so that both apply the same checks. For heph's own crates.
#[doc(hidden)]
pub struct AdapterHost {
    adapter: Arc<dyn Adapter>,
    info: AdapterInfo,
}

impl std::fmt::Debug for AdapterHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterHost")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl AdapterHost {
    /// Fails if the adapter's [`AdapterInfo`] is not valid.
    pub fn new(adapter: Arc<dyn Adapter>) -> anyhow::Result<Self> {
        let info = adapter.info();
        let AdapterInfo {
            name,
            kinds,
            requires_summary,
        } = &info;
        check(name, requires_summary)?;
        ensure!(
            !kinds.contains(&ComponentKind::Hosts),
            "the host `{name}` lists `{}`: an adapter cannot run a plugin that has hosts itself",
            ComponentKind::Hosts
        );
        Ok(Self { adapter, info })
    }

    pub fn info(&self) -> &AdapterInfo {
        &self.info
    }

    pub fn check_requires(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
    ) -> Result<(), RequiresError> {
        self.adapter.check_requires(plugin, requires)
    }

    /// The guest's components.
    pub fn start(&self, guest: Guest) -> anyhow::Result<ComponentParts> {
        Ok(self.adapter.start(guest)?.into_parts())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Says(AdapterInfo);

    impl Adapter for Says {
        fn info(&self) -> AdapterInfo {
            self.0.clone()
        }

        fn check_requires(&self, _: &str, _: &serde_json::Value) -> Result<(), RequiresError> {
            Ok(())
        }

        fn start(&self, _: Guest) -> anyhow::Result<Components> {
            anyhow::bail!("not under test")
        }
    }

    fn refused(name: &str, kinds: &[ComponentKind]) -> Option<String> {
        let info = AdapterInfo::new(name, kinds, "nothing");
        let host = AdapterHost::new(Arc::new(Says(info)));
        host.err().map(|why| why.to_string())
    }

    #[test]
    fn an_adapter_that_lists_hosts_is_refused() {
        let mut kinds = ComponentKind::ALL.to_vec();
        kinds.retain(|kind| *kind != ComponentKind::Hosts);
        assert_eq!(refused("lines", &kinds), None);
        kinds.push(ComponentKind::Hosts);
        let why =
            "the host `lines` lists `hosts`: an adapter cannot run a plugin that has hosts itself";
        for kinds in [&kinds[..], &[ComponentKind::Hosts]] {
            let said = refused("lines", kinds);
            assert_eq!(said.as_deref(), Some(why));
        }
    }

    /// A manifest names the host by its name.
    #[test]
    fn an_adapter_has_a_name() {
        for name in ["", "Lines", "text.lines", "a-b"] {
            let why = format!("the host's name {name:?} is not {NAME_RULE}");
            assert_eq!(refused(name, &[]), Some(why));
        }
    }

    /// The author of the host must see this error. Without the check, the first to see it is a user
    /// whose heph refuses the plugin.
    #[test]
    fn a_host_says_no_more_than_heph_takes() {
        let host = |summary: usize| {
            let info = AdapterInfo::new("lines", &[], "x".repeat(summary));
            let host = AdapterHost::new(Arc::new(Says(info)));
            host.map(drop).map_err(|why| format!("{why:#}"))
        };
        assert_eq!(host(256), Ok(()));
        let summary = "the host `lines`: what it says that it takes in `requires` has 257 bytes, \
                       over the limit of 256";
        assert_eq!(host(257), Err(summary.to_owned()));
    }
}
