//! The `buildfile` provider: discovers packages by walking the filesystem for
//! BUILD files and evaluates them as Starlark, plus the BUILD-file LSP. This
//! crate does not depend on the `engine` crate: the LSP reaches the engine
//! through the `LspEngine` trait. The `engine` library then builds without the
//! `starlark` crates, which are slow to compile.
#![cfg_attr(
    test,
    expect(
        clippy::get_unwrap,
        clippy::assertions_on_result_states,
        clippy::unwrap_in_result,
        clippy::assertions_on_constants,
        clippy::cloned_ref_to_slice_refs,
        unused_imports,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod pluginbuildfile;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;
