//! heph's side of a connection to a plugin: what the two know of each other,
//! which is a plugin's parts ([`parts`]) and the hosts that run plugins
//! ([`host`]). The engine is not needed to write either.

pub mod assets;
pub mod host;
pub mod parts;
