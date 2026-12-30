//! Rust SDK for writing heph plugins.
//!
//! A plugin is a `cdylib` that depends on this crate and on no other of heph's.
//! [`export!`] makes the library one that heph loads, and [`Plugin`] is what it
//! has. An author implements one trait for each thing in it:
//!
//! | What | Trait | Added with |
//! |---|---|---|
//! | runs targets | [`ManagedDriver`] | [`Plugin::driver`] |
//! | declares targets | [`Provider`](provider::Provider) | [`Plugin::provider`] |
//! | is called by BUILD files | [`PluginFn`](function::PluginFn) | [`Plugin::function`] |
//! | runs other drivers' programs | [`ExecRunner`](exec_runner::ExecRunner) | [`Plugin::runner`] |
//! | obtains credentials | [`CredentialSource`](credential::source::CredentialSource) | [`Plugin::source`] |
//! | presents credentials | [`CredentialPresenter`](credential::CredentialPresenter) | [`Plugin::presenter`] |
//! | is a remote cache | [`CacheBackendFactory`](cache_backend::CacheBackendFactory) | [`Plugin::cache_backend`] |
//! | hears of a build | [`Hook`](hook::Hook) | [`Plugin::hook`] |
//!
//! For now only a plugin in heph's own tree can have a hook: the SDK doesn't
//! name the events yet, because a new field in one would break an author's code.
//!
//! `docs/PLUGINS.md`, "Authoring a native plugin", goes from an empty directory
//! to a loaded plugin.
//!
//! A plugin that is built loads in every later heph. Its source code has no such
//! promise: a new major version of this SDK may change what is here, and an author
//! who chooses to upgrade may have to edit code.

// The contract that an author writes against, and all that its signatures name: a plugin depends on
// this crate and on no other of heph's.
//
// Only a new major version takes a name away, so what only heph needs stays out. A name can be added
// at any time, and what is named here can grow (`tests/root/author_types_gate.rs`).

/// What a remote cache is.
pub mod cache_backend {
    pub use hplugin::cache_backend::{
        BackendContext, BackendDecl, BackendFailure, CacheBackend, CacheBackendFactory,
        FailureKind, HostRewrite, HttpsHost, OpenRequest, Opened,
    };
}

/// Reading the `options:` that the plugin was given.
pub mod config {
    pub use hplugin::config::{Options, decode_opt, deny_unknown};
}

/// What hears of a build.
pub mod hook {
    pub use hplugin::hook::Hook;
}

/// Credentials: who presents one, who obtains it, and what a plugin declares about both.
pub mod credential {
    pub use hplugin::credential::{
        AcceptedField, Admission, CheckRequest, CiDetector, Claim, ConfigSection,
        CredentialPresenter, EnvClaim, EnvName, ExpiryNote, HelperCall, HelperField,
        HelperFieldType, IdTokenProvider, ListenerDecl, ListenerHandle, Material, MergePart,
        MergeRequest, Merged, NoJwtExp, PluginCredentialDecl, PresentRequest, PresenterDecl,
        Rendered, RespondRequest, ServeRequest, ServeResponse,
    };

    /// The parameters and values of a function that declares a credential.
    pub mod declare {
        pub use hplugin::credential::declare::{
            ExecSource, common_params, exec_source_ty, literal, login_ty, opt_argvs, opt_pass_env,
            opt_str_map, opt_string, opt_strings, pass_env_param, positional_strings,
            presentation_ty, presentation_ty_with, pure_fn, pure_fn_positional, req_string,
            req_strings, strs,
        };
    }

    /// Templates and settings, read as heph's own presenters read them.
    pub mod kit {
        pub use hplugin::credential::kit::{
            RenderCtx, check_template, decode_config, helper_call, no_deferred, render, require,
            shell_join, template_requires,
        };
    }

    /// A source that the user signs in to.
    pub mod sign_in {
        pub use hplugin::credential::sign_in::{
            ChoiceFrom, ChoiceRequest, ChoiceSlot, ChoiceUnavailable, Chosen, CommandExit,
            HostRefusal, LoginContext, LoginRequest, SessionStatus, SignIn, SignInDecl,
            SignInReport, SignInStatus,
        };
    }

    /// Where a credential comes from.
    pub mod source {
        pub use hplugin::credential::source::{
            Acquired, CommandOutput, CommandRequest, CredentialSource, EnvLookup, FILES_KIND,
            MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
        };
    }
}

/// What a [`ManagedDriver`](crate::ManagedDriver) is asked and answers.
pub mod driver {
    pub use hplugin::driver::{
        Allotment, ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
        CredentialMount, Deferred, Disposition, DriverField, DriverSchema, Foreground, HostPath,
        InputHash, MaxAgeLocal, ParseRequest, ParseResponse, PtyStdio, Resources, RunClock, RunDef,
        RunDefInput, RunDefOutput, RunDefPath, RunInput, RunOptions, RunRequest, RunStdio,
        ScratchMount, Signal, SourceMap, TargetAddr, Timeout,
    };

    /// What a target is, as its driver's `parse` answers it.
    pub mod targetdef {
        pub use hplugin::driver::input_facts::{READ_ONLY_ANNOTATION, STAGE_PER_FILE_ANNOTATION};
        pub use hplugin::driver::targetdef::{
            CacheConfig, DependentsKey, Entrypoint, FailureOutput, Input, InputMode, InputOrigin,
            Output, SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION, TargetDef, Workdir,
        };

        /// Where an output lies.
        pub mod path {
            pub use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
        }
    }

    /// What a run gets of the targets that it needs.
    pub mod inputartifact {
        pub use hplugin::driver::inputartifact::{InputArtifact, Type};
    }

    /// What a run answers beside its declared outputs.
    pub mod outputartifact {
        pub use hplugin::driver::outputartifact::{
            Content, ContentFile, ContentPath, ContentRaw, OutputArtifact, Type,
        };
    }

    /// What a target's run finds in its sandbox.
    pub mod sandbox {
        pub use hplugin::driver::sandbox::{Dep, Env, EnvValue, Mode, Sandbox, Tool};
    }
}

/// What a target's run made, as a provider gets it.
pub mod eresult {
    pub use hplugin::eresult::{ArtifactMeta, EResult, MetaKind};
}

/// The errors that heph tells apart, and what a failed run can leave.
pub mod error {
    pub use hplugin::error::{
        CancelledError, CycleError, Exit, FailureArtifacts, FailureWriteBack, FileEvalFailed,
        ProcessFailed, RemoteProcessFailed, failure_artifacts, failure_out_artifact,
        failure_write_back, is_cancelled, log_file_artifact, process_exit, with_failure_artifacts,
        with_failure_write_back, with_run_exit,
    };
}

/// Functions that BUILD files call.
pub mod function {
    pub use hplugin::function::{
        DeclaredState, DeclaredTarget, FnArgs, FnCallContext, FnOutcome, FunctionCaller, PluginFn,
        PluginFnDef, is_valid_name_segment, spec_params, spec_params_doc,
    };
}

/// What declares targets.
pub mod provider {
    pub use hplugin::provider::{
        Approval, AttachDecl, AttachEntry, CheckedMeta, ConfigRequest, ConfigResponse, DocWarning,
        EndpointDecl, EndpointName, EndpointSpec, EntryKind, GetError, GetRequest, GetResponse,
        ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse, ListedFacts, MetaDecl,
        MetaError, ParamDecl, PoolName, ProbeRequest, ProbeResponse, Provider, ProviderExecutor,
        SpecSource, State, StateField, StateSchema, TargetMeta, TargetSpec,
    };
}

/// What runs targets. heph makes the sandbox of each run and collects its outputs.
pub use hdriver_support::driver_managed::{
    InputList, ManagedDriver, ManagedRunInput, ManagedRunRequest, ManagedRunResponse,
};

/// How each call is told that nobody waits for it any more.
pub use hcore::hasync::Cancellable;

/// Targets' addresses, and what selects targets.
pub mod addr {
    pub use hmodel::htaddr::{Addr, parse_addr, parse_addr_with_base};
    pub use hmodel::htmatcher::{ListedFacts, Matcher};
    pub use hmodel::htpkg::PkgBuf;
}

/// The values of a BUILD file, and the signature of a function that takes them.
pub mod value {
    pub use hcore::htvalue::Value;
    pub use hcore::htvalue::signature::{FnSignature, Param, ParamType, StructField};
}

/// What an exec runner is.
pub mod exec_runner {
    pub use hexecrunner::SpecRewrite;
    pub use hexecrunner::client::{ClientEndpoint, ClientRoute};
    pub use hexecrunner::registry::{ExecRunner, HostRoute, RunnerCtx};
}

/// Of other people's crates, what the signatures of an author's traits name, in the versions that they
/// mean. `async_trait` goes on an `impl` of a trait here that has `async` methods.
///
/// On purpose, and no more than these (`tests/root/author_types_gate.rs`): each keeps its major version
/// here for as long as this crate keeps its own, whatever heph itself moves to.
pub use {anyhow, async_trait::async_trait, futures::future::BoxFuture, serde_json};

/// Running a program in the caller's terminal, for a driver that honours
/// `RunStdio::Inherit` (an entrypoint's run). The same spawn exec uses:
/// inherited fds 0–2, the caller's dispositions, signal mask and open-file
/// limit restored (they travel on the run's `Foreground`: pass them on with
/// [`with_foreground`](foreground::ForegroundCommand::with_foreground), not
/// field by field), the pid tracked with the host's supervisor, and the run's
/// signals relayed by [`ForegroundChild::wait`](foreground::ForegroundChild::wait)
/// without ever signalling a reaped pid. The wait also tells the host the tool
/// has exited the moment it reaps it, so a signal heph receives from then on no
/// longer reads as cancelling the tool. `with_foreground` carries that hook too;
/// there is nothing else to call.
///
/// ```ignore
/// let RunStdio::Inherit(fg) = std::mem::take(&mut req.options.stdio) else { … };
/// let cmd = ForegroundCommand::new(program, args, env, cwd).with_foreground(&fg);
/// let (child, _) = spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), ctoken).await?;
/// let exit = child?.wait(fg.signals, ctoken).await?;
/// ```
///
/// A driver that declares [`Entrypoint::with_pty`](driver::targetdef::Entrypoint::with_pty)
/// also gets `RunStdio::Pty` on a default run: the same spawn with
/// [`with_slave`](foreground::ForegroundCommand::with_slave), and
/// [`wait_pty`](foreground::ForegroundChild::wait_pty) in place of `wait`. Without
/// that bit the run stays `Inherit`.
pub mod foreground {
    pub use hexecrunner::foreground::{ForegroundChild, ForegroundCommand, spawn_foreground};
    pub use hexecrunner::{PathPolicy, RunnerRef, SpawnedAs};
}

/// A plugin's own files: their target addresses and in-process reads, and
/// what a native plugin owes the cache for them (I7, I22).
pub mod files;
pub use files::{FileDigest, PluginTree, VerifiedFile, plugin_file, plugin_file_in, plugin_name};

mod backend_runtime;
mod callback_error;
mod log_filter;
mod seam_panic;
#[path = "serve/mod.rs"]
mod serve;

/// What a library exports with [`export!`]: the plugin, and what heph gives it as it is made.
pub use serve::{Assets, CreateCx, Has, Need, Plugin, PluginDef, WalkIgnore, heph, source_map};

/// For [`export!`] and heph's own tests.
#[doc(hidden)]
pub use serve::{Exported, Library, capi};

// The old interface, until every plugin has moved.
mod backend;
mod capabilities;
mod create;
mod ctx;
mod guest;
mod logsink;
#[path = "credential.rs"]
mod old_credential;
#[path = "serve.rs"]
mod old_serve;
mod runnerhost;
mod supervisor;

pub mod stabby {
    /// The shared stable-ABI contract (types crossing the cdylib boundary).
    pub use hplugin_stabby::abi;

    pub use crate::backend::{make_dyn_backend, named_cache_backends};
    /// The plugin instance's handle on its host: `ctx.asset(name)` reads the
    /// plugin's own files in process.
    pub use crate::ctx::PluginCtx;
    pub use crate::guest::GuestExecutor;
    pub use crate::logsink::{install_log_filter, install_log_sink};
    pub use crate::old_credential::{
        encode_credential_decl, make_dyn_presenter, make_dyn_source, named_presenters,
        named_sources,
    };
    pub use crate::old_serve::{
        cdylib_runtime_handle, guest_functions, make_dyn_hook, make_dyn_managed_driver,
        make_dyn_plugin_managed_driver, make_dyn_plugin_provider, make_dyn_provider,
        make_plugin_functions, named_boxed_managed_driver, named_managed_driver,
    };
    pub use crate::runnerhost::{install_runner_host, make_dyn_runner};
    pub use crate::supervisor::{install_supervisor, supervisor_sink};

    /// The cdylib create-entry config, and its decoder from the bytes the host
    /// hands `heph_plugin_create` — which also records the host's capabilities
    /// for this plugin ([`host_capabilities`]).
    pub use crate::capabilities::{
        create_config_from_bytes, host_capabilities, require_entrypoint_support,
    };
    pub use plugin_abi::convert_stabby::{CreateConfig, HostCapabilities};

    /// The body of a cdylib's `heph_plugin_create`: decode the config, build
    /// the components, and report a create error or panic to the host, which
    /// fails the plugin's load with it.
    pub use crate::create::create_entry;

    /// The ABI version this transport builds against.
    pub use plugin_abi::ABI_SEMVER;

    /// The body of a cdylib's required `heph_plugin_abi_semver` entry: a
    /// pointer to [`ABI_SEMVER`], NUL-terminated and `'static`. The host reads
    /// it before calling anything else and refuses a plugin from an ABI it does
    /// not load — or one that does not export the entry at all.
    /// [`export_host_entries!`](crate::export_host_entries) exports it.
    pub fn abi_semver() -> *const std::ffi::c_char {
        plugin_abi::ABI_SEMVER_C.as_ptr()
    }
}

/// Export every host entry a cdylib plugin needs besides its own
/// `heph_plugin_create`: the ABI version, the log sink and filter, the process
/// supervisor and the exec-runner host. Invoke it once at the root of the
/// cdylib crate, which must depend on `stabby` itself:
///
/// ```ignore
/// plugin_sdk::export_host_entries!();
/// ```
///
/// Each entry is optional to the host except the ABI version, so one a plugin
/// forgot to export would only degrade: its logs vanish, its children go
/// unsupervised, its targets cannot name a runner. Exporting them all from
/// here means a new entry reaches every plugin built against this SDK.
///
/// - `heph_plugin_abi_semver`: the [`ABI_SEMVER`](crate::stabby::ABI_SEMVER) the
///   plugin was built for. The host reads it before anything else and refuses
///   a plugin from an ABI it does not load. A plain C symbol, not a stabby
///   export, so it reads the same whatever stabby layout either side has.
/// - `heph_plugin_set_log_sink`: the host's sink for this cdylib's `tracing`
///   events. The cdylib links its own `tracing`, whose global subscriber is
///   never set, so without it every log the plugin emits vanishes.
/// - `heph_plugin_set_log_filter`: the host's filter as protobuf `LogFilter`
///   bytes, so events it would discard are dropped here instead of forwarded.
/// - `heph_plugin_set_supervisor`: the host's process-supervisor client. The
///   cdylib links its own `proc`, whose tracker the host's startup never
///   reached, so without it every child the plugin spawns goes unregistered
///   with the sidecar and is orphaned on a hard kill of the host.
/// - `heph_plugin_set_runner_host`: the host's runner registry. The cdylib
///   links its own `execrunner`, whose registry the engine's
///   `install_exec_runner_host` never reached, so without it a target that
///   names a `runner` fails with "no runner host is installed in this
///   component" rather than running in the environment it asked for.
#[macro_export]
macro_rules! export_host_entries {
    () => {
        #[unsafe(no_mangle)]
        pub extern "C" fn heph_plugin_abi_semver() -> *const ::std::ffi::c_char {
            $crate::stabby::abi_semver()
        }

        #[stabby::export]
        pub extern "C" fn heph_plugin_set_log_sink(sink: $crate::stabby::abi::DynLogSink) {
            $crate::stabby::install_log_sink(sink);
        }

        #[stabby::export]
        pub extern "C" fn heph_plugin_set_log_filter(filter: stabby::vec::Vec<u8>) {
            $crate::stabby::install_log_filter(&filter);
        }

        #[stabby::export]
        pub extern "C" fn heph_plugin_set_supervisor(sup: $crate::stabby::abi::DynSupervisor) {
            $crate::stabby::install_supervisor(sup);
        }

        #[stabby::export]
        pub extern "C" fn heph_plugin_set_runner_host(host: $crate::stabby::abi::DynRunnerHost) {
            $crate::stabby::install_runner_host(host);
        }
    };
}
