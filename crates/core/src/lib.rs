// Foundational leaf crate: zero dependencies on any other heph crate. Holds the
// primitives every layer reuses (cancellation, memoization, value model, hashing,
// platform/version metadata, artifact-content tar helpers, deferred cleanup).
//
// Restriction lints in `[workspace.lints.clippy]` are production guards; test code
// legitimately uses panicking helpers. Mirror the monolith's test exemption here.
#![cfg_attr(
    test,
    expect(
        clippy::assertions_on_result_states,
        clippy::unwrap_used,
        clippy::undocumented_unsafe_blocks,
        clippy::let_underscore_must_use,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod approval_notice;
pub mod blocking;
pub mod capacity;
pub mod case_clash;
pub mod debug_hash;
pub mod defer;
pub mod diagnostic;
pub mod events;
pub mod failure;
pub mod failure_log;
pub mod fsutil;
pub mod hartifactcontent;
pub mod hasync;
pub mod hmemoizer;
pub mod htplatform;
pub mod htvalue;
pub mod panics;
pub mod paths;
pub mod pending;
pub mod process;
pub mod redact;
pub mod references;
pub mod session_record;
pub mod shutdown;
pub mod suggest;
pub mod sysres;
pub mod template;
pub mod units;
pub mod userdir;
pub mod version;
