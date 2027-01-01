//! Engine-free workspace configuration.
//!
//! Owns the `.hephconfig` YAML shape ([`ConfigYaml`]), the loader that layers
//! the profiles ([`load_from_root`]), and the discovery of the workspace root
//! ([`get_root`]). It does not depend on the engine. Code that runs *before* the
//! engine starts, such as the self-upgrade check in `main`, can read the config
//! without linking the engine.
//!
//! This crate stops at the file shape, where every field is optional, and at the
//! merge of the layers. The engine resolves a [`ConfigYaml`] into its runtime
//! config through an extension trait of its own.

// Tests may panic, index and assert on fixtures, so the workspace restriction
// lints do not apply to them. This is `allow`, not `expect`, because not every
// listed lint fires in this crate's tests.
#![cfg_attr(
    test,
    allow(
        clippy::panic_in_result_fn,
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::assertions_on_result_states,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

mod cache_uri;
mod config_yaml;
mod entry_at;
mod home_dir;
mod network;
mod options;
mod root;
mod schema;
mod unknown;

pub use cache_uri::shown_cache_uri;
pub use config_yaml::*;
pub use entry_at::{LinePart, PluginsBlock, plugin_entry_at, plugins_block};
pub use home_dir::{DEFAULT_HOME_DIR, HEPH_DIR_PREFIX, HomeDir, NonUtf8HomeDir, normalize};
pub use network::{CaVariable, NetworkConfig};
pub use options::{Options, decode_opt, deny_unknown};
pub use root::{get_cwd, get_root};
pub use schema::config_json_schema;
pub use unknown::unknown_builtin;
