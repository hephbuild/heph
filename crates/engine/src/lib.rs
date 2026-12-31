//! The build/execution engine: provider/driver registries, the result + execute
//! pipeline, local + remote caches, GC, request state, sandbox cleanup.
//!
//! The engine owns the registry and wires the always-on builtins. It resolves
//! the `plugins:` config: it applies the built-in plugins, and loads the manifest
//! plugins through the plugin store (see `engine::plugin_load`). The bin
//! registers the in-process plugin factories before it gives the plugin list to
//! the engine.
#![cfg_attr(
    test,
    expect(
        clippy::get_unwrap,
        clippy::panic_in_result_fn,
        clippy::assertions_on_result_states,
        clippy::unwrap_in_result,
        clippy::unreachable,
        clippy::let_underscore_must_use,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod engine;
