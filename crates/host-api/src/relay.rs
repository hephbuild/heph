//! A host that passes messages on ([`Relay`]). Unstable: it can change in any release.

use crate::adapter::check;
use crate::{GuestFiles, RequiresError};
use async_trait::async_trait;
use plugin_abi::feature::Class;
use plugin_abi::link::{Object, Remote};
use plugin_abi::protocol::features;
use std::sync::Arc;

/// A host whose guests speak heph's plugin protocol themselves. It starts a guest and passes on the
/// messages of the two sides, unread. Its guests can have components of every kind.
///
/// Tested only with guests that are native libraries. This crate has no help for a guest that is reached
/// by frames, such as a program over a socket. The author of such a host writes the table of references,
/// the cancels and the drops of calls.
///
/// When such a guest dies, the host must fail the guest's running calls with an `Error`. Closing the
/// connection of a native guest does not do that: a running call continues until it has its answer.
///
/// Unstable: it can change in any release.
#[async_trait]
pub trait Relay: Send + Sync {
    /// Asked once, when the host is loaded.
    fn info(&self) -> RelayInfo;

    /// As [`Adapter::check_requires`](crate::Adapter::check_requires).
    fn check_requires(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
    ) -> Result<(), RequiresError>;

    /// Starts one guest. If heph drops this future before it is done, nothing of the guest may be left.
    async fn open(&self, guest: GuestFiles, heph: HephEnd) -> anyhow::Result<GuestEnd>;
}

/// What a [`Relay`] says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RelayInfo {
    pub name: String,
    pub requires_summary: String,
    pub carries: Vec<String>,
}

impl RelayInfo {
    /// - `name`: the host's name within its plugin.
    /// - `requires_summary`: what the host takes in `requires`, for a message to users.
    /// - `carries`: the names of the protocol's `link` features and raised limits that work between
    ///   heph and a guest. One that is not in the list is off for the guest.
    pub fn new(
        name: impl Into<String>,
        requires_summary: impl Into<String>,
        carries: &[&str],
    ) -> Self {
        Self {
            name: name.into(),
            requires_summary: requires_summary.into(),
            carries: carries.iter().map(|&name| name.to_owned()).collect(),
        }
    }

    /// Fails if this is not valid. For heph's own crates.
    #[doc(hidden)]
    pub fn checked(self) -> anyhow::Result<Self> {
        let Self { name, carries, .. } = &self;
        check(name, &self.requires_summary)?;
        let carried = |name: &str| {
            let mut known = features::ALL.iter().filter(|it| it.name == name);
            known.any(|it| matches!(it.class, Class::Link | Class::RaisedLimit))
        };
        if let Some(wrong) = carries.iter().find(|name| !carried(name)) {
            anyhow::bail!(
                "the host `{name}` says that it carries {wrong:?}, which is neither a `link` \
                 feature nor a raised limit"
            );
        }
        Ok(self)
    }
}

/// heph, as a guest reaches it.
#[derive(Debug)]
#[non_exhaustive]
pub struct HephEnd {
    /// What heph says of itself. Pass it to the guest unchanged.
    pub hello: Vec<u8>,
    /// What the guest calls. Drop it when the guest has ended.
    pub root: Arc<Remote>,
}

impl HephEnd {
    /// For heph's own crates.
    #[doc(hidden)]
    pub fn new(hello: Vec<u8>, root: Arc<Remote>) -> Self {
        Self { hello, root }
    }
}

/// A guest that was started, as heph reaches it.
#[non_exhaustive]
pub struct GuestEnd {
    /// What the guest says of itself, unchanged.
    pub hello: Vec<u8>,
    /// What heph calls. The guest ends when this is dropped. The drop runs on a thread that must not
    /// block. `None` means that the guest refuses heph, and its hello says why.
    pub root: Option<Arc<dyn Object>>,
}

impl GuestEnd {
    pub fn new(hello: Vec<u8>, root: Option<Arc<dyn Object>>) -> Self {
        Self { hello, root }
    }
}

impl std::fmt::Debug for GuestEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestEnd")
            .field("hello", &self.hello)
            .field("root", &self.root.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(name: &str, carries: &[&str]) -> Option<String> {
        let info = RelayInfo::new(name, "nothing", carries);
        info.checked().err().map(|why| why.to_string())
    }

    /// Without this, a misspelled name would turn a feature off for the guest, and nothing would say
    /// why.
    #[test]
    fn a_relay_carries_only_what_there_is() {
        let carries = ["plugin.assets", "run.attached"];
        assert_eq!(refused("wasm", &carries), None);
        for wrong in ["plugin.asset", "driver"] {
            let why = format!(
                "the host `wasm` says that it carries {wrong:?}, which is neither a `link` feature \
                 nor a raised limit"
            );
            assert_eq!(refused("wasm", &[carries[0], wrong]), Some(why));
        }
        assert!(refused("a.b", &[]).is_some());
    }
}
