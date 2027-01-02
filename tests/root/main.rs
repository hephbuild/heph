//! The root package's integration tests, linked into one test binary.
//!
//! Each file is a module, because every separate `tests/*.rs` binary links all
//! of `heph` again. Select a file with a name filter:
//! `cargo test --test root ci_gate::`.
//!
//! Five files stay separate binaries under `tests/`, because they touch state
//! that belongs to the whole process and libtest runs a binary's tests as
//! threads of one process:
//!
//!   - `supervisor.rs` re-executes its own binary with `--exact <name>`
//!     (`supervisor_*` tests), and serialises spawns behind a process-wide
//!     lock;
//!   - `handle_drop_reaps.rs`, `wait_with_output_pipe.rs` and
//!     `process_watcher_stress.rs` exercise the process-wide child watcher
//!     (reaping, the kqueue/pidfd registrations, a burst of concurrent
//!     children), and are sensitive to timing: any other test that spawns
//!     children in the same process changes what they measure;
//!   - `heph_cwd.rs` sets `HEPH_CWD`, which the cwd, root and cwd package
//!     read once per process: its test must be the first to resolve them.
//!
//! `test_layout::every_test_file_is_compiled` holds that list, and fails when
//! a file under an aggregated directory is not declared by its `main.rs`.

mod added_cas_cli;
mod author_types_gate;
mod build_fmt_cli;
mod c_layer_gate;
mod cache_tier_gate;
mod ci_failure_output;
mod ci_gate;
mod cla;
mod clean_cli;
mod codegen_json_cli;
mod codegen_removed_cli;
mod config_schema_cli;
mod coreutils_cli;
mod darwin_linker;
mod descriptors_gate;
mod dev_debuginfo;
mod docs_example;
mod download_cas_cli;
mod endpoint_cli;
mod execrunner_gate;
mod family_cli;
mod feature_unification;
mod gc_cli;
mod gen_script;
mod hello_gate;
mod incomplete_cli;
mod inspect_file_cli;
mod install_release_plugins;
mod json_cli;
mod json_out_cli;
mod json_print_gate;
mod license_notice;
mod limited_plugin_cli;
mod lint_gate;
mod load_stable_gate;
mod log_cmd;
mod lsp_lifecycle;
mod missing_target_cli;
mod number_free_core_gate;
mod old_plugins_cli;
mod origin_id_gate;
mod pattern_table;
mod patterns;
mod plugin_agnostic_gate;
mod plugin_host_gate;
mod plugin_layout_gate;
mod plugin_library_gate;
mod plugin_log_table_gate;
mod plugin_scripts_contract;
mod prepare_cli;
mod resources_gate;
mod result_for_gate;
mod run_outputs_cli;
mod runtime_read_inspect_cli;
mod scoped_dispatch_gate;
mod stack_status;
mod target_dir_script;
mod test_layout;
mod tool_plugin_hosts_cli;
mod tst_script;
mod vendor_word_gate;
mod version_json;
mod wasm_docs_gate;
