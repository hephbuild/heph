//! The kinds of component that a plugin can have.

use std::fmt;

/// A component kind an entry serves, in kind order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
}

impl ComponentKind {
    /// Every kind, in kind order.
    pub const ALL: [Self; 8] = [
        Self::Providers,
        Self::Drivers,
        Self::Functions,
        Self::Hooks,
        Self::Runners,
        Self::Presenters,
        Self::Sources,
        Self::CacheBackends,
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
        }
    }

    /// The kind an `entries` key names, if this heph knows it.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }
}

impl fmt::Display for ComponentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}
