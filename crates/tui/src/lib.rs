//! Terminal UI: progress rendering (interactive ratatui and CI line modes), the
//! log sink, and pausing the TUI for a prompt. The binary drives it. It does
//! not depend on the engine: build events and the shutdown trigger come from
//! the `core` crate. It keeps the use of ratatui and crossterm in one crate.
#![cfg_attr(
    test,
    expect(
        clippy::assertions_on_result_states,
        clippy::err_expect,
        unused_imports,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

pub mod tui;
