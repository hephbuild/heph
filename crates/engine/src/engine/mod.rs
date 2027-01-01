#[expect(
    clippy::module_inception,
    reason = "module and struct share name by design"
)]
pub mod engine;
pub use engine::Engine;
pub use engine::EngineFuse;
#[cfg(any(test, feature = "test-support"))]
pub use engine::LocalCacheWriteHold;
pub use engine::{
    CacheBackendInfo, HttpsHostInfo, PluginDriver, PluginFactory, PluginInfo, PluginInit,
    PluginParts, validate_plugin_name,
};
pub use hplugin_runtime::connection::{FeatureOff, NotImplemented, PluginConnection};
pub mod config;
pub use config::Config;
pub use config::ConfigYamlExt;
pub use config::DEFAULT_SPILL_THRESHOLD_BYTES;
pub use config::MemCacheOptions;
pub use config::ScratchOptions;
pub use hconfig::{DEFAULT_HOME_DIR, HomeDir};
// The YAML config types, the loader and the search for the workspace root are in
// the `config` crate, which does not depend on the engine. So code that runs
// before the engine, such as the self-upgrade check, can read the config. They
// are re-exported here for the callers that use the `crate::engine` paths.
pub use hconfig as config_yaml;
pub use hconfig::{FuseConfig, FuseMode, get_cwd, get_root};
pub mod plugin_host;
mod plugin_load;
pub use hplugin_store::Removal as PluginStoreRemoval;
pub use plugin_load::manifest as plugin_manifest;
pub use plugin_load::pack as plugin_pack;
pub use plugin_load::remote as plugin_remote;
pub use plugin_load::{
    FailedPlugin, FoundOrRefused, FoundPlugin, PluginLoad, RefusedPlugin,
    remove_legacy_plugin_cache,
};
pub mod approval;
mod artifact_hash;
mod build_cycle;
pub mod diag;
pub mod execrunner_host;
pub use approval::{ApprovalHandler, ApprovalNotice, ApprovalRequest, read_notice_from_store};
pub(crate) mod cache_backend_registry;
pub use cache_backend_registry::{
    CloudHostUri, DuplicateBackendScheme, MissingBackend, MissingCacheBackend,
};
pub mod cache_credential;
pub mod codegen_lock;
pub mod credential;
mod credential_claims;
mod credential_env_key;
pub mod credential_flight;
pub(crate) mod credential_listener;
pub mod credential_presenter;
pub mod credential_refresh;
pub(crate) mod credential_sandbox;
pub mod credential_socket;
pub mod credential_state;
pub mod credential_store;
mod cwd;
pub mod deferred;
pub mod discovery;
mod entrypoint_fields;
pub mod file_targets;
pub mod file_view;
pub mod live_credential;
pub use file_targets::{
    Explain, ExplainReason, ExplainTarget, FileTargets, FileTargetsRefused, MAX_ROWS, PatternCount,
    Skipped,
};
pub use file_view::FileView;
pub mod key_record;
pub mod params;
pub use discovery::{Discovery, Gaps};
pub use hplugin::error::FamilyUnbound;
pub use params::{ParamError, refusal};
pub mod lsp;
pub use lsp::EngineLsp;
#[cfg(any(test, feature = "test-support"))]
pub mod fault_provider;
mod group_select;
mod result;
#[cfg(any(test, feature = "test-support"))]
pub mod sign_in_fixture;
mod transparent_merge;
pub use credential::{Acquired, CredentialTeardown, ResolvedCredential, WalkStep};
pub use credential_store::{CredentialStore, Material};
pub use cwd::get_cwp;
// The plugin contract (driver, provider, error, targetdef, eresult, htspec) is
// in the `heph-plugin` crate. It is re-exported here for the callers that use
// the `crate::engine` paths.
pub use hplugin::driver;
pub use hplugin::error;
pub use hplugin::hook;
mod cache_codec;
mod engine_end;
pub use engine_end::EngineEnding;
pub mod event;
#[cfg(test)]
mod event_secrets_tests;
mod labels;
pub use labels::LabelSource;
pub mod listed;
mod local_cache;
mod local_cache_fs;
mod local_cache_mem;
mod local_cache_spill;
mod local_cache_sqlite;
pub use cache_db_space::{
    CacheDbSpace, CompactAction, CompactReport, ReclaimPolicy, SpaceShortfall, VacuumMode,
};
#[cfg(any(test, feature = "test-support"))]
pub use local_cache_sqlite::MaintenanceOverrides;
mod cache_db_space;
#[cfg(test)]
pub(crate) mod local_cache_test_double;
mod local_cache_tmp;
pub mod network_check;
mod not_found;
pub use not_found::MissingTarget;
mod packages;
mod plugin_claims;
pub use plugin_claims::{Claim as ClaimedName, ReservedClaim};
pub mod references;
mod remote_cache;
mod remote_cache_credential;
mod states;
pub use states::{PackageStates, StatesOptions};
mod remote_cache_latency;
mod remote_cache_objstore;
mod remote_cache_plugin;
pub use hplugin::provider;
pub use remote_cache::{CacheLatency, RemoteCacheDef, RemoteCacheSet, UnsignedWriteCache};
mod deppath;
pub mod query;
pub mod request_state;
pub use request_state::ShellTarget;
mod revdeps;
pub mod spec;
pub use result::ArtifactMeta;
pub use result::BatchResult;
pub use result::EResult;
pub use result::OutputMatcher;
pub use result::OutputPaths;
pub use result::ResultOptions;
pub use result::{InteractiveInner, InteractiveWrapper, RunEnd, TerminalUse};
pub use result::{culprit_on_chain, failure_record_of, walk_failure_record};
pub use spec::EngineTargetSpec;
// The managed-driver contract is in `heph-driver-support`, which has no FUSE
// code. The FUSE backend and the routing bridge are in `heph-driver-bridge`.
// Both are re-exported here for the callers that use the `crate::engine` paths.
// `managed_register` adds `Engine::new_managed_driver`, which needs the state of
// the engine and the pluginexec shell fallback.
pub use hdriver_bridge::driver_managed_fuse;
pub use hdriver_support::driver_managed;
pub use hdriver_support::driver_managed_os;
mod execute;
pub mod failure_gc;
pub(crate) mod failure_record;
pub use failure_record::chain_hints;
pub mod failure_slot;
mod home_lock;
mod host_paths;
pub mod invoke;
pub mod log_api;
pub(crate) mod max_age_local;
mod plugin_files;
pub mod plugin_listing;
pub mod wall_clock;
pub use log_api::{
    FollowStep, LogFollower, LogInfo, LogNotStreamed, LogOptions, LogSource, LogUnavailable,
    NoOutputYet, OpenLog,
};
#[cfg(any(test, feature = "test-support"))]
pub use plugin_files::PluginFileCounters;
mod in_place_built;
mod output_case;
#[cfg(feature = "test-support")]
pub use output_case::fail_on_clash as fail_on_clash_for_tests;
pub mod output_listing;
pub use output_listing::{FailureOutputs, ListedFile, ListedGroup, ListedKind, OutputListing};
pub(crate) mod run_log;
pub mod run_timeout;
pub use invoke::{
    InvocationInUse, InvocationStartHook, InvocationStarted, InvokeOutcome, InvokeRequest,
    PrepareRequest, PreparedEndpoint, PreparedInvocation, invocation_failure_record,
};
pub(crate) mod invoke_sandbox;
pub use invoke_sandbox::{ForeignEntry, InvalidInvocationId, InvocationHolder, InvocationId};
mod keyed_file_lock;
mod managed_register;
mod result_lock;
pub use result_lock::{LockBackend, ResultLock};
#[cfg(test)]
pub(crate) mod cache_test_support;
mod clean;
mod codegen_compare;
mod expand;
pub mod fanout;
pub use clean::CleanStats;
mod gc;
mod superseded;
pub use gc::GcStats;
pub mod gitignore;
mod grow_stack;
mod hashin_mode;
mod link;
mod matcher_spec;
pub mod matcher_target;
mod meta;
mod realize;
pub mod resource_pool;
pub mod runtime_load;
pub mod sandbox_cleaner;
pub mod scratch;
pub mod scratch_remote;
pub mod scratch_store;
pub mod validate;

/// Shared runtime for sync tests that construct an [`Engine`]. `Engine::new`
/// captures the current tokio runtime for its request memoizers, so a plain
/// `#[test]` must enter one first. The runtime is static, so handles captured
/// from it stay valid until the test process ends.
#[cfg(test)]
pub(crate) fn test_rt_enter() -> tokio::runtime::EnterGuard<'static> {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("test runtime")
    })
    .enter()
}
