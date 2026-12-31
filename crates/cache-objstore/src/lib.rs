//! A remote cache [`CacheBackend`](hplugin::cache_backend::CacheBackend) over
//! the `object_store` crate: the part every object-store backend shares,
//! whichever store it builds.
//!
//! The engine builds its own `http(s)://`, `file://` and `memory://` caches with
//! it. A cache backend plugin builds its own store with it, and turns on that
//! store's object_store feature in its own `Cargo.toml`. This crate holds
//! everything that does not depend on which store is behind it:
//!
//! - [`ObjStoreBackend`]: the [`CacheBackend`](hplugin::cache_backend::CacheBackend)
//!   impl over any `ObjectStore`: streamed transfers to and from the host's
//!   files, a store-wide request bound, and a refused credential typed as
//!   [`BackendFailure::auth`](hplugin::cache_backend::BackendFailure::auth).
//! - The stall bounds: [`InactivityReader`] on a read, a per-write bound on an
//!   upload, and a bound on opening an object.
//! - The auth classifier: [`AuthError`], [`is_auth_chain`] and [`mark`].
//! - The client every networked store shares: [`NegotiatingConnector`],
//!   [`retry_config`], [`transfer_opts`], [`build_with_opts!`].
//! - [`SchemeEnv`]: how a store's environment is split between heph's own
//!   namespaces and the ambient one.
//! - What every backend plugin builds the same way: [`env_prefixes`],
//!   [`material_error`], a credentialed cache's signer
//!   ([`MaterialCredential`]) and an unsigned cache's ([`NoCredential`]),
//!   and the signing settings no cache reads ([`SchemeEnv::split_signing`]).
//! - What may be said of a cache's URI and endpoint, which can hold a
//!   password: [`parse_uri`], [`bucket_uri`], [`object_prefix`],
//!   [`Endpoint`].
//!
//! `object_store` is re-exported so a backend builds its store against the same
//! version. The plugin's own object_store dependency turns on the feature of its
//! store, which cargo unifies into this one.

mod auth;
mod backend;
mod client;
mod endpoint;
mod env;
mod plugin_support;
mod uri;

pub use auth::{AuthError, is_auth_chain, mark};
pub use backend::{InactivityReader, ObjStoreBackend, ReadCounter, StoreErrorClassifier};
pub use client::{
    INACTIVITY_TIMEOUT, NegotiatingConnector, REQUEST_TIMEOUT, StatusConnector,
    ensure_rustls_provider_installed, retry_config, transfer_opts,
};
pub use endpoint::Endpoint;
pub use env::{SchemeEnv, Signing, SigningSetting};
pub use object_store;
pub use plugin_support::{MaterialCredential, NoCredential, env_prefixes, material_error};
pub use uri::{bucket_uri, object_prefix, parse_uri};

#[cfg(test)]
mod tests;
