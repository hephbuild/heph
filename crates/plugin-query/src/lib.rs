//! The `query` provider: each of its targets is a group of what a query matches,
//! resolved through the engine's `ProviderExecutor`. It depends only on the
//! plugin contract and on the builtins it uses (`plugingroup`).
#![cfg_attr(
    test,
    expect(
        clippy::get_unwrap,
        clippy::err_expect,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod pluginquery;
