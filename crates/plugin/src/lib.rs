//! The plugin contract: the trait + data surface every `Provider`/`Driver`
//! implements and the engine consumes. Sits below both the engine and the
//! plugins so neither needs to depend on the other's concrete types.
//!
//! - `provider` — `Provider`/`ProviderExecutor` traits, `TargetSpec`.
//! - `function` — `PluginFn` (a BUILD-file `heph.<plugin>.<fn>`), its outcome,
//!   and the engine's `FunctionRegistry` / `FunctionSlot`.
//! - `driver` — `Driver` trait, `TargetAddr`, the `targetdef` target-def model,
//!   sandbox config, input/output artifact descriptors, `DriverSchema`.
//! - `eresult` — `EResult`/`ArtifactMeta`, the execution result data.
//! - `htspec` — declarative target-config spec/schema/parser (derive-backed).
//! - `error` — typed provider/driver errors.
#![cfg_attr(
    test,
    expect(
        clippy::assertions_on_result_states,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]
#![cfg_attr(
    not(feature = "in-tree"),
    allow(
        unreachable_patterns,
        reason = "an arm for a variant that an author's build doesn't know, where a crate below has `in-tree`"
    )
)]

pub mod cache_backend;
pub mod config;
pub mod credential;
pub mod diagnostic;
pub mod driver;
pub mod eresult;
pub mod error;
pub mod function;
pub mod function_calls;
pub mod hook;
pub mod htspec;
pub mod load_error;
pub mod lsp;
pub mod param_ref;
pub mod provider;

// The `htspec` derive macros (SpecEnum/SpecStruct/…) expand to code that
// references `crate::htvalue`. Alias it here so those expansions resolve inside
// this crate, the same way they did in the monolith.
pub(crate) use hcore::htvalue;
