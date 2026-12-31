//! The `go` provider and its drivers: they discover Go packages, build libs and
//! bins, generate test mains, handle embeds, and more. This crate depends on the
//! plugin contract, `driver-support`, and the exec and query plugins that it
//! composes.
#![cfg_attr(
    test,
    expect(
        clippy::get_unwrap,
        clippy::assertions_on_result_states,
        clippy::unimplemented,
        clippy::cloned_ref_to_slice_refs,
        unused_imports,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod plugingo;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;
