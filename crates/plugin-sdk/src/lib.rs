//! Rust SDK for writing heph plugins.
//!
//! A plugin is a `cdylib` that depends on this crate and on no other of heph's.
//! [`export!`] makes the library one that heph loads, and [`Plugin`] is what it
//! contains. An author implements one trait for each component in it:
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
//! | runs other plugins | [`Adapter`](host::Adapter) | [`Plugin::adapter`] |
//!
//! Only a plugin in heph's own tree can have a hook. The SDK does not export the
//! types of the events, because a new field in one would break an author's code.
//!
//! `docs/PLUGINS.md`, "Authoring a native plugin", goes from an empty directory
//! to a loaded plugin.
//!
//! A plugin that is built loads in every later heph. Its source code has no such
//! promise: a new major version of this SDK may change what is here, and an author
//! who chooses to upgrade may have to edit code.

// This crate exports the traits that an author implements, and every type that their signatures name,
// because a plugin depends on no other crate of heph's.
//
// Only a new major version may remove a name, so do not export what only heph needs. A name can be
// added at any time, and an exported type can grow (`tests/root/author_types_gate.rs`).

/// What a remote cache is.
pub mod cache_backend {
    pub use hplugin::cache_backend::{
        BackendContext, BackendDecl, BackendFailure, CacheBackend, CacheBackendFactory,
        FailureKind, HostRewrite, HttpsHost, OpenRequest, Opened,
    };
}

/// Hosts, on which other plugins run.
pub mod host {
    pub use host_api::{
        Adapter, AdapterInfo, ComponentKind, Components, Guest, GuestAsset, GuestFiles, NoSuchFile,
        RequiresError,
    };
}

/// A host whose guests speak heph's plugin protocol themselves ([`Plugin::relay`]). Unstable: it can
/// change in any release.
#[cfg(feature = "unstable-relay")]
pub mod relay {
    pub use crate::serve::relay::{encode_error, pass_guest_on, pass_heph_on};
    pub use host_api::{GuestEnd, HephEnd, Relay, RelayInfo};
    // The types of the two ends: an `Object` is served, a `Remote` is called.
    pub use plugin_abi::link::{
        Cancel, Failure, Message, Object, Outcome, Payload, Peer, Ref, Refs, Refusal, Remote,
        ReplyFuture, Request, Start, Started,
    };
}

/// Reading the `options:` that the plugin was given.
pub mod config {
    pub use hplugin::config::{Options, decode_opt, deny_unknown};
}

/// Hooks, which get the events of a build.
pub mod hook {
    pub use hplugin::hook::Hook;
}

/// Credentials: who presents one, who obtains it, and what a plugin declares about both.
///
/// While a target runs, its driver can ask a credential that answers requests.
/// The credentials are in [`RunRequest::credentials`](crate::driver::RunRequest::credentials).
/// This gets the headers that authenticate a GET of `url`:
///
/// ```
/// use plugin_sdk::anyhow::{self, Context as _};
/// use plugin_sdk::{driver::CredentialMount, serde_json::json};
///
/// async fn headers_for(mount: &CredentialMount, url: &str) -> anyhow::Result<Vec<u8>> {
///     let helper = mount.helper.as_ref();
///     let helper = helper.with_context(|| format!("{} answers no request", mount.addr))?;
///     helper.ask(None, json!({ "uri": url }).to_string().as_bytes()).await
/// }
/// ```
///
/// The answer is JSON: `{"headers": {"<name>": ["<value>"]}}`, or
/// `{"refused": "<reason>"}` for a url that the credential does not cover. In an
/// answer with both, `refused` counts. Ask right before each request, because
/// heph then refreshes a credential that has lapsed. heph redacts the values of
/// the headers from the run's log. A heph without the feature
/// `run.ask_credential` gives a loaded plugin no helper.
///
/// The cache key does not say which identity ran the target, and heph checks
/// none of the following for a driver:
///
/// - Fail the run on an error, on a refusal, and where a credential that the run
///   needs has no helper. Never send the request without the identity: a server
///   can then send other bytes, and heph would store them.
/// - An answer must not select content. Refuse a header that does, such as
///   `Accept*`, `Range`, `If-*` or `User-Agent`, and one that the driver sets
///   itself. Put whatever else decides which bytes come back into the def hash.
/// - The bytes can depend on the identity. Require a pin of them, such as a
///   checksum, or tell the user to set `cache = False` on the target.
/// - Keep the answer out of errors, files and the run's output.
pub mod credential {
    pub use hplugin::credential::{
        AcceptedField, Admission, CheckRequest, CiDetector, Claim, ConfigSection, CredentialHelper,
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

/// The requests that a [`ManagedDriver`](crate::ManagedDriver) gets, and its answers.
pub mod driver {
    pub use hplugin::driver::{
        Allotment, ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
        CredentialMount, Deferred, Disposition, DriverField, DriverSchema, Foreground, HostPath,
        InputHash, MaxAgeLocal, ParseRequest, ParseResponse, PtyStdio, Resources, RunClock, RunDef,
        RunDefInput, RunDefOutput, RunDefPath, RunInput, RunOptions, RunRequest, RunStdio,
        ScratchMount, Signal, SourceMap, TargetAddr, Timeout,
    };

    /// The definition of a target, which its driver's `parse` returns.
    pub mod targetdef {
        pub use hplugin::driver::input_facts::{READ_ONLY_ANNOTATION, STAGE_PER_FILE_ANNOTATION};
        pub use hplugin::driver::targetdef::{
            CacheConfig, DependentsKey, Entrypoint, FailureOutput, Input, InputMode, InputOrigin,
            Output, SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION, TargetDef, Workdir,
        };

        /// The paths of an output.
        pub mod path {
            pub use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
        }
    }

    /// The artifacts that a run gets from the targets that it needs.
    pub mod inputartifact {
        pub use hplugin::driver::inputartifact::{InputArtifact, Type};
    }

    /// The artifacts that a run returns in addition to its declared outputs.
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

/// The result of a target's run, as a provider gets it.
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

/// The token that tells a call to stop, because nobody waits for its answer.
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

/// The third-party crates that the signatures of an author's traits name, in the versions that these
/// signatures use. Put `async_trait` on an `impl` of a trait from here that has `async` methods.
///
/// Export no others (`tests/root/author_types_gate.rs`). Each keeps its major version here for as long
/// as this crate keeps its own, even if heph itself upgrades.
pub use {anyhow, async_trait::async_trait, futures::future::BoxFuture, serde_json};

/// Running a program in the caller's terminal, for a driver that supports
/// `RunStdio::Inherit` (an entrypoint's run). The exec driver uses the same
/// spawn:
///
/// - The program inherits fds 0–2.
/// - It gets the caller's signal dispositions, signal mask and open-file limit.
///   They are in the run's `Foreground`. Pass them on with
///   [`with_foreground`](foreground::ForegroundCommand::with_foreground), not
///   field by field.
/// - The host's supervisor tracks its pid.
/// - [`ForegroundChild::wait`](foreground::ForegroundChild::wait) relays the
///   run's signals to it, and never signals a reaped pid.
/// - The wait tells the host that the tool has exited as soon as it reaps it.
///   heph then does not take a later signal as a cancel of the tool.
///   `with_foreground` passes that hook on too, so there is nothing else to call.
///
/// ```ignore
/// let RunStdio::Inherit(fg) = std::mem::take(&mut req.options.stdio) else { … };
/// let cmd = ForegroundCommand::new(program, args, env, cwd).with_foreground(&fg);
/// let (child, _) = spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), ctoken).await?;
/// let exit = child?.wait(fg.signals, ctoken).await?;
/// ```
///
/// A driver that declares [`Entrypoint::with_pty`](driver::targetdef::Entrypoint::with_pty)
/// gets `RunStdio::Pty` on a default run. Use the same spawn with
/// [`with_slave`](foreground::ForegroundCommand::with_slave), and
/// [`wait_pty`](foreground::ForegroundChild::wait_pty) in place of `wait`. Without
/// that declaration the run stays `Inherit`.
pub mod foreground {
    pub use hexecrunner::foreground::{ForegroundChild, ForegroundCommand, spawn_foreground};
    pub use hexecrunner::{PathPolicy, RunnerRef, SpawnedAs};
}

/// A plugin's own files: their target addresses and in-process reads, and
/// what a native plugin must do for the cache when it uses them.
pub mod files;
pub use files::{FileDigest, PluginTree, VerifiedFile, plugin_file, plugin_file_in, plugin_name};

mod backend_runtime;
mod callback_error;
mod log_filter;
mod seam_panic;
mod serve;

/// What a library exports with [`export!`]: the plugin, and what heph gives to the code that builds it.
pub use serve::{Assets, CreateCx, Has, Need, Plugin, PluginDef, WalkIgnore, heph, source_map};

/// For [`export!`] and heph's own tests.
#[doc(hidden)]
pub use serve::{Exported, Library, capi};
