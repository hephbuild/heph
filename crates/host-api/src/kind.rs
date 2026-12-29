//! The kinds of component that a plugin can have.

use plugin_abi::feature::Feature;
use plugin_abi::protocol::features;
use std::fmt;

/// A component kind an entry serves, in kind order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum ComponentKind {
    Providers,
    Drivers,
    Functions,
    Hooks,
    Runners,
    /// Credential presenters.
    Presenters,
    /// Credential source kinds.
    Sources,
    /// Remote cache backends.
    CacheBackends,
    /// Hosts, on which other plugins run.
    Hosts,
}

impl ComponentKind {
    /// Every kind that a manifest's `entries` can have, in kind order. A later release can have more.
    pub const ALL: &'static [Self] = &[
        Self::Providers,
        Self::Drivers,
        Self::Functions,
        Self::Hooks,
        Self::Runners,
        Self::Presenters,
        Self::Sources,
        Self::CacheBackends,
        Self::Hosts,
    ];

    /// The `entries` key.
    pub fn key(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Drivers => "drivers",
            Self::Functions => "functions",
            Self::Hooks => "hooks",
            Self::Runners => "runners",
            Self::Presenters => "presenters",
            Self::Sources => "sources",
            Self::CacheBackends => "cache_backends",
            Self::Hosts => "hosts",
        }
    }

    /// The feature of heph's plugin protocol that a component of this kind is. For heph's own crates.
    #[doc(hidden)]
    pub fn feature(self) -> &'static Feature {
        match self {
            Self::Providers => &features::PROVIDER,
            Self::Drivers => &features::DRIVER,
            Self::Functions => &features::FUNCTION,
            Self::Hooks => &features::HOOK,
            Self::Runners => &features::RUNNER,
            Self::Presenters => &features::CREDENTIAL_PRESENTER,
            Self::Sources => &features::CREDENTIAL_SOURCE,
            Self::CacheBackends => &features::CACHE_BACKEND,
            Self::Hosts => &features::HOST,
        }
    }

    /// The kind an `entries` key names, if this heph knows it.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.key() == key)
    }
}

impl fmt::Display for ComponentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}
