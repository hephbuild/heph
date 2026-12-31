//! Target addressing and selection: the `//package:name` address (`htaddr`),
//! package paths (`htpkg`), labels (`htlabel`), and the composable matcher
//! predicate (`htmatcher`). It depends on no other heph crate. The engine
//! evaluates a matcher against a target def (`engine::matcher_target`), so this
//! crate needs no driver or target-def types.
#![cfg_attr(
    test,
    expect(
        clippy::get_unwrap,
        clippy::assertions_on_result_states,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod endpoint;
pub mod htaddr;
pub mod htlabel;
pub mod htmatcher;
pub mod htpkg;
pub mod htquery;
pub mod plugin_path;
