//! The crate's integration tests, linked into one test binary.
//!
//! Each file is a module of one harness. As its own `tests/*.rs` binary, each
//! would statically link all of `heph`, and those links would take most of the
//! build time and disk. Select a file with a name filter:
//! `cargo test -p e2e --test e2e clean::`.
//!
//! Not every file belongs here. `credential.rs`, `oci_credential.rs`,
//! `deferred.rs`, `entrypoint.rs`, `run_terminal.rs`, `nix_locked.rs` and
//! `nix_network.rs` stay separate binaries under `tests/` because they call
//! `std::env::set_var`.
//! libtest runs a binary's tests as threads of one process, so every other test
//! here would see a variable that one test sets. `failure_memory.rs` stays
//! separate because it re-executes its own binary, one process per reading of
//! `ru_maxrss` (the peak memory of a process).
//!
//! The root crate's `every_test_file_is_compiled` checks that each file under
//! this directory is declared below. It also fails on a new top-level test file
//! that is not on its list of separate binaries.

#[path = "../common/mod.rs"]
mod common;

// `#[derive(Spec)]` expands to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;

mod added_cas;
mod added_cas_client;
mod added_cas_credential;
mod added_cas_oci;
mod added_cas_request;
mod approval_gate;
mod archive;
mod attached_targets;
mod blame;
mod buildfile_checks;
mod cache_backend_plugin;
mod cache_credential;
mod cache_credential_closure;
mod cache_load;
mod cache_object_paths;
mod cache_outcome;
mod case_clash;
mod clean;
mod codegen_commands;
mod codegen_in_place;
mod codegen_index_read;
mod codegen_index_write;
mod codegen_keep_import;
mod core_resource;
mod credential_claims;
mod credential_derived_key;
mod credential_errors;
mod credential_helper_type;
mod credential_http;
mod credential_kinds;
mod credential_live;
mod credential_presenter;
mod credential_producer_key;
mod credential_refresh;
mod credential_refresh_ahead;
mod credential_secret_output;
mod credential_sign_in;
mod credential_sso_account;
mod credential_store_sweep;
mod credential_tools;
mod credential_vendor_functions;
mod credential_vendor_keys;
mod credential_walk;
mod cycles;
mod decl_site_hashin;
mod deferred_places;
mod deps;
mod devenv_runner;
mod devenv_stand_in;
mod discovery;
mod driver_dep_address;
mod endpoints;
mod engine_core;
mod engine_sanity;
mod event_secrets;
mod execrunner;
mod execrunner_declared;
mod failure_events;
mod failure_out;
mod failure_parity;
mod failure_report;
mod failure_resources;
mod failure_secrets;
mod failure_slot;
mod file_targets;
mod force;
mod forced_runs;
mod fs_glob;
mod gh_release_asset;
mod glob_metachar_package;
mod go_format_glob;
mod go_govet;
mod group;
mod group_by_pattern;
mod group_scoped_keys;
mod group_selection;
mod guest_def_hash;
mod hashes_golden;
mod hashin_mode;
mod home_dir;
mod host_paths;
mod http_fetch;
mod input_clash;
mod inspect_failure;
mod jq_plugin;
mod json_field_costs;
mod label_select;
mod listed_facts;
mod log_api;
mod log_cmd;
mod lsp_listing;
mod matrix;
mod max_age_local;
mod names;
mod not_found_hint;
mod oci;
mod oci_docker;
mod oci_image;
mod oci_origin_id_keys;
mod oci_runner;
mod option_values;
mod origin_id_keys;
mod output_case;
mod output_links;
mod output_path_text;
mod plugin_buildfile;
mod plugin_callback_cause;
mod plugin_cli;
mod plugin_files;
mod plugin_fn_declarations;
mod plugin_functions;
mod plugin_load;
mod provider_address_args;
mod query;
mod query_shortened_answer;
mod query_wait_cycle;
mod recorded_entries;
mod recorded_hashes;
mod recorded_outputs;
mod references;
mod relocate;
mod relocate_files;
mod remote_cache;
mod resources;
mod result_outputs;
mod run_json;
mod run_log;
mod run_timeout;
mod runner_failure_hint;
mod runtime_read;
mod sandbox_pool;
mod scratch;
mod source_location;
#[cfg(target_os = "macos")]
mod spawn_without_fork;
mod starlark_host;
mod starlark_plugins;
mod suggestions;
mod tool_env;
mod tool_plugin_hosts;
mod validate;
mod workspace_cleanup;
