//! A remote cache [`CacheBackend`](hplugin::cache_backend::CacheBackend) over
//! the `object_store` crate: the part every object-store backend shares,
//! whichever store it builds.
//!
//! Core builds its own `http(s)://`, `file://` and `memory://` caches with it,
//! and a cache backend plugin builds its own store with it, turning on that
//! store's object_store feature in its own manifest. What is here is everything that
//! does not depend on which store is behind it:
//!
//! - [`ObjStoreBackend`]: the [`CacheBackend`](hplugin::cache_backend::CacheBackend)
//!   impl over any `ObjectStore`: streamed transfers to and from the host's
//!   files, a store-wide request bound, and a refused credential typed as
//!   [`BackendFailure::auth`](hplugin::cache_backend::BackendFailure::auth).
//! - The stall bounds: [`InactivityReader`] on a read, a per-write bound on an
//!   upload, and a bound on opening an object.
//! - The auth classifier: [`AuthError`], [`mark`], and [`auth_classifying`] for
//!   a store's credential provider.
//! - The client every networked store shares: [`NegotiatingConnector`],
//!   [`retry_config`], [`transfer_opts`], [`build_with_opts!`].
//! - [`SchemeEnv`]: how a store's environment is split between heph's own
//!   namespaces and the ambient one.
//! - What every backend plugin builds the same way: [`env_prefixes`],
//!   [`material_error`], a credentialed cache's signer
//!   ([`MaterialCredential`]) and an unsigned cache's ([`NoCredential`]),
//!   and the signing settings no cache reads ([`SchemeEnv::split_signing`]).
//!
//! `object_store` is re-exported so a backend builds its store against the same
//! version; the plugin's own object_store dependency turns on its store's
//! feature, which cargo unifies into this one.

mod auth;
mod backend;
mod client;
mod env;
mod plugin_support;

pub use auth::{
    AuthError, TransientCheck, auth_classifying, classify_credential_error, is_auth_chain, mark,
    no_transient_source,
};
pub use backend::{InactivityReader, ObjStoreBackend, ReadCounter, StoreErrorClassifier};
pub use client::{
    INACTIVITY_TIMEOUT, NegotiatingConnector, REQUEST_TIMEOUT, config_on,
    ensure_rustls_provider_installed, retry_config, transfer_opts,
};
pub use env::{SchemeEnv, Signing, SigningSetting};
pub use object_store;
pub use plugin_support::{MaterialCredential, NoCredential, env_prefixes, material_error};

#[cfg(test)]
mod tests;
