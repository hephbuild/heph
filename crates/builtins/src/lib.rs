//! The builtin providers and drivers, which are always on. They depend only on
//! the contract in the `plugin` crate, never on the engine: `Engine::new`
//! registers them, so a dependency on the engine would be a cycle.
//!
//! - `pluginfs` — the `fs` provider + driver (filesystem targets).
//! - `plugingroup` — the `group` driver (aggregate targets).
//! - `pluginrelocate` — the `relocate` driver (one dep's files at other paths).
//! - `plugincredential` — the `auth.credential` driver (identity declarations) and
//!   the `heph.auth.*` functions.
//! - `pluginscratch` — the `scratch` driver (persistent cache-directory declarations).
//! - `pluginstatictarget` — in-memory static target provider (tests/wiring).
//! - `plugintextfile` — the `textfile` driver.
//! - `plugintemplate` — the `template` driver (minijinja rendering).
//! - `pluginhostbin` — the host-binary provider + driver.

pub mod plugincredential;
pub mod pluginfs;
pub mod plugingroup;
pub mod pluginhostbin;
pub mod pluginrelocate;
pub mod pluginscratch;
pub mod pluginstatictarget;
pub mod plugintemplate;
pub mod plugintextfile;
mod raw_file;

// The `htspec` derive macros expand to code referencing `crate::htvalue` and
// `crate::htspec`. These aliases make those expansions resolve in this crate.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;
