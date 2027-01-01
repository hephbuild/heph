//! The `http_fetch` plugin. Its managed driver downloads a file from the
//! internet as a cacheable target output. Its presenter (`pluginhttp::bearer`)
//! authenticates such a request.
#![cfg_attr(
    test,
    expect(
        clippy::let_underscore_must_use,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod pluginhttp;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;
