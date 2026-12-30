//! Wire ABI types for heph external plugins.
//!
//! This crate is the raw wire layer the plugin transport shares. Plugin authors
//! do NOT use it directly — they use the SDK (`plugin-sdk`), which sits on top.
//!
//! - [`pb`] re-exports the buffa-generated message types (source of truth,
//!   generated from `proto/plugin/v1/*.proto` via `buf`).
//! - [`convert_stabby`] holds the conversions between the [`pb`] wire types and the
//!   in-process `hplugin`/`hmodel`/`hcore` types, and the presence rules every
//!   decoder follows (see its module docs).
//!
//! The cold, low-volume Provider/Driver methods cross the cdylib boundary as
//! protobuf-encoded [`pb`] bytes; the hot `ProviderExecutor` callbacks cross as
//! native stabby vtable calls (see `plugin-stabby`).

// The generated code names this crate from outside, so that a test can compile it too.
extern crate self as plugin_abi;

/// The buffa-generated wire message types (`heph.plugin.v1`). Every singular
/// field has explicit presence (edition 2024): `Option<T>` for scalars, strings,
/// bytes and enums, `MessageField<T>` for messages.
pub use hproto_gen::heph::plugin::v1 as pb;

/// ABI semantic version. Since 0.17.0 it is read at load: a plugin exports it
/// (`heph_plugin_abi_semver`, a plain C symbol, so it reads the same whatever
/// stabby layout the plugin was built with), and the host refuses a plugin
/// that does not match `^`[`MIN_PLUGIN_ABI`] before calling anything else in
/// it. stabby's structural `get_stabbied` check still guards the frozen
/// surface on top of that. `scripts/abi-check.sh` fails CI if the ABI surface
/// changed without a bump, so the version history documents *why* a break
/// happened.
///
/// The convention, from 0.17.0 on (pre-1.0): an **additive** change bumps the
/// **patch**; a **break** bumps the **minor** and raises `MIN_PLUGIN_ABI` to
/// the new `x.y.0`. The 0.14.0 and 0.15.0 entries below predate it — they were
/// additive minors, and there was no version check to read them.
///
/// 0.28.0 (a break): `ctx.asset`. `StableFunctionRegistry` gains
/// `asset(name, cancel_key) -> AssetTree` and `cancel_asset(cancel_key)`,
/// after its existing method: a native plugin reads its own lazy or start-up
/// assets in-process, the host fetching a lazy one once per engine. A new
/// vtable method changes the type report of `CreateFn`, which takes the
/// registry, so `get_stabbied` refuses a 0.27 plugin too. `CreateConfig.name`
/// becomes normative (the SDK's `plugin_file` builds addresses from it); no
/// wire field changes. `MIN_PLUGIN_ABI` rises to 0.28.0 and every plugin is
/// rebuilt (BREAKING for third-party plugins).
///
/// 0.27.1 (additive, a patch): `CacheConfig.dependents_key` (5, an enum) —
/// what a target's dependents are keyed on. Absent or unknown is its real
/// output hashes, as before; `HASHIN` (1) is its own `hashin`; 2 is reserved
/// and refused. The skew, both ways: a 0.27.0 plugin sends none. A 0.27.1
/// plugin on an older host has it dropped at decode, so dependents are keyed on
/// the real output hashes: a slower cold build, never a wrong one. No plugin
/// must be rebuilt.
///
/// Also in 0.27.1: `INPUT_ORIGIN_DRIVER` (11), an input the driver adds
/// itself. An older peer reads it as `Unspecified`, which only a host that
/// knows `HASHIN` tells apart from it.
///
/// 0.27.0 (a break, of meaning): `Input.origin_id` says where the run reads
/// the input, and the host binds its bytes as they are in the target's cache
/// key (`driver::targetdef::Input::origin_id` holds the rules an id must
/// keep). Nothing on the wire tells an id made to the rules from an older
/// one, so `MIN_PLUGIN_ABI` rises to 0.27.0 and an older plugin is refused at
/// load rather than keyed on ids that promise nothing. An input with no
/// `origin_id` is refused, from `parse` and from `apply_transitive`, and so is
/// one merged from a `transitive` under an id of the target's own inputs.
/// Beyond that the host has only the plugin's word: rebuilding a plugin
/// asserts that its ids keep the rules, and one that gives a single id to
/// inputs whose order matters to its run gets stale results.
///
/// 0.26.2 (additive, a patch): `ProviderExecutor::states_at`, the states one
/// package declares, crosses the seam. `StableExecutor` is unchanged: a
/// `states_under` call whose prefix is `"\0states_at\0"` followed by the
/// package path asks for that package only, not its subtree, and registers no
/// dep edge, like `states_under` ([`states_prefix`]). The host announces that
/// it answers one with `HostCapabilities.states_at` (2; absent reads as no),
/// and a guest sends one only then: an older host would take it for a package
/// path and answer an empty success. Any other prefix starting with a NUL is
/// an error on the host, and a guest never forwards one as a package path. An
/// old plugin on a new host, and a new plugin on an old one, keep the
/// `states_under` walk of the whole subtree: the right answer, still slow and
/// still failing on an unrelated broken file below the package. Both new: a
/// `states_at` call evaluates one package. `MIN_PLUGIN_ABI` stays, no plugin
/// must be rebuilt; to get the fast path one must be rebuilt and call
/// `states_at`, and an executor of its own that wraps the guest's must forward
/// it, or it silently gets the subtree walk. The encoding is wire-only and
/// frozen: stabby's check cannot see it.
///
/// 0.26.1 (additive, a patch): a runner ref keeps its `|group`. The
/// exec-runner seam's `PrepareRequest.addr` is the runner ref as the target
/// declared it, which may now carry `|group`; the host decodes it as a
/// target ref and refuses one with a group, since a runner is read whole (its
/// whole output is its config). Skew either way is safe: an older cdylib
/// sends the bare address and never trips the host's check (expansion still
/// refuses the `|group` for it), and an older host would fail to parse a
/// `|group` a newer cdylib sends, which is a refusal too. (`Input.dep_name`,
/// a dep's name, deliberately has no wire field: only in-process drivers name
/// deps, and encoding a named input is refused.)
///
/// 0.26.0 (a break): remote cache backends cross the seam. `PluginComponents`
/// gains `cache_backends` (`NamedBackend`: a `StableCacheBackend` under its local
/// name), a layout change, so `MIN_PLUGIN_ABI` rises to 0.26.0 and every
/// plugin must be rebuilt. The handle has three frozen methods: a synchronous
/// `call` (`BACKEND_DECLARATION`, `BACKEND_CLOSE`), an `open` future that
/// takes a `StableBackendContext` the plugin owns from then on (one call,
/// `CONTEXT_MATERIAL`) and answers the instance's id and remedy, and an
/// `invoke` future for the per-instance operations (`BACKEND_GET_TO_FILE`,
/// `BACKEND_PUT_FROM_FILE`, `BACKEND_READ_SMALL`, `BACKEND_WRITE_SMALL`,
/// `BACKEND_EXISTS`, `BACKEND_LIST_NAMES`). The declaration (`BackendDecl`)
/// carries the backend's `schemes`, the credential kinds it `accepts`, its
/// `env_namespace`, `kind_label` and `https_hosts`; a presenter's
/// `MaterialKindDecl` gains `aliases` (absent reads as none). Requests are
/// serde-JSON of
/// `hplugin::cache_backend::wire`, small objects cross as raw bytes, and a
/// failure reply carries a 4-byte kind (0 other, 1 refused credential, 2 an
/// operation the host's credential skipped; an unknown kind reads as other)
/// before its `plugin.v1.Error`
/// (`plugin_stabby::backend_wire`). In the same version, never released
/// apart: a presenter may declare an HTTP `listener` (`PresenterDecl.listener`:
/// the request `headers` forwarded and whether the `body` is, absent when
/// unset), which the host opens per presentation and answers through two
/// presenter methods: `PRESENTER_ADMIT` (8, `ServeRequest` without material
/// → `Admission`), which judges each request before any material is
/// fetched, then for an admitted one `PRESENTER_SERVE` (7, `ServeRequest` →
/// `ServeResponse`); `PresentRequest` gains `listener` (`ListenerHandle`:
/// the address and a per-listener secret; absent reads as none). Method ids
/// and serde-default fields, no layout of their own. Also folded in (D-S1,
/// on the conditions `ABI_VERSIONING.md` records): a source that signs in
/// itself, source ids `SOURCE_SIGN_IN` (4), `SOURCE_LOGIN` (5) and
/// `SOURCE_SIGN_IN_STATUS` (6, `heph auth status`'s read of one credential's
/// sign-in) and context ids 6–12 (state, stored choice, the terminal and a
/// choice, the last two refused outside a login); `Acquired::NeedsLogin`
/// gains a serde-default `reason`. No "unknown method" fallback: every
/// plugin that loads dispatches id 4.
///
/// 0.25.1 (additive, a patch): `CacheConfig.max_age_local_ms` (4, `uint64`) —
/// how old a target's local cache entry may be and still hit (D17); absent is
/// no max age, a present 0 is refused. Never hashed. The skew, both ways: a
/// 0.25.0 plugin sends none, so its targets have no max age, as before. A
/// 0.25.1 plugin on a 0.25.0 host has it dropped at decode, so the target's
/// local entry hits forever; its `remote_enabled` is already false (the SDK
/// lowers a max age to remote off), so no remote hit brings back a stale
/// entry on either host. No plugin must be rebuilt.
///
/// 0.25.0 (a break): credential presenters and source kinds cross the seam.
/// `PluginComponents` gains `presenters` and `sources` (named handles to
/// `StableCredentialPresenter` / `StableCredentialSource`), a layout change,
/// so `MIN_PLUGIN_ABI` rises to 0.25.0 and every plugin must be rebuilt.
/// Calls go through a frozen `invoke(method, bytes)` dispatch whose requests
/// are serde-JSON of the `hplugin::credential` types and whose replies are a
/// tagged envelope (`plugin_stabby::credential_wire`): new methods are new
/// ids, not a vtable change. Presenter methods 1–6: declaration, present,
/// requires, merge, respond, and check (`PRESENTER_CHECK`, at parse: the
/// claims a presentation makes on a consumer). The `PresenterDecl` carries
/// what a presenter renders and what its plugin reserves through it (`kinds`,
/// `content_selectors`, `env_prefixes`, `owned_names`) and its claim rules
/// (`uniform_claims`, `env_claim`). `PluginComponents.credential_decl` is
/// serde-JSON of what the plugin declares as a whole, presenters or not
/// (`PluginCredentialDecl`: `ci_detectors`, `id_token_providers`; empty
/// bytes for none). `SOURCE_YIELDS` takes `[config, kinds]` (every
/// registered `MaterialKindDecl`). A source's probe and acquire get a
/// `StableSourceContext` the host answers from (env, the registered kinds
/// (`CONTEXT_KINDS`, 5), program lookup, a command run through the host's
/// exec runner).
///
/// 0.24.0 (a break): attached targets. `GetResponse.meta` (2, `TargetMeta`:
/// a target's doc, params with optional defaults, attach entries as
/// declared, listed args and `endpoints` (6, `EndpointDecl`: name, protocol,
/// port, program)), `ListedFacts.attach_hint` (4) and `family` (5),
/// `DeclaredTarget`'s `doc`/`params`/`attach` (7–9) and `endpoints` (11),
/// and `SchemaField.deferred` (5). `endpoint` joins the deferred kinds compiled into each
/// cdylib's decoder (`DEFERRED_KINDS`): `${endpoint:<name>}` is claimed in a
/// deferrable field and rendered at run from `RunRequest.endpoints`, and a
/// decoder built before it would not refuse one in a field that takes none.
/// The
/// host checks a plugin's meta at decode with the check BUILD evaluation
/// runs. A break, not a patch: an old host
/// would skip `meta` and run a family as an ordinary target, so a 0.24
/// plugin must be refused there, and an old plugin's field-less answers
/// would read as "no params" here. `MIN_PLUGIN_ABI` rises to 0.24.0 and
/// every plugin is rebuilt (BREAKING for third-party plugins).
///
/// 0.23.0 (a break): `${runtime_read://pkg:name}`, a deferred value read at
/// run like `${read://…}` whose producer's content never reaches the
/// consumer's cache key. The wire gains `INPUT_ORIGIN_RUNTIME_READ` (10) on
/// `InputOrigin`, display only like every origin (an older peer reads it as
/// `UNSPECIFIED`). The break is not the enum: each cdylib compiles in its own
/// list of the reference kinds heph resolves (`hcore::template::DEFERRED_KINDS`),
/// which both its spec decoder (`reject_deferred_reference`) and its managed
/// run (`complete_deferred`) consult. A 0.22 plugin would let
/// `${runtime_read://…}` through a plain `String` field as literal text, and
/// leave it unsubstituted in a field that needs the sandbox, then cache the
/// run as a success. So `MIN_PLUGIN_ABI` rises to 0.23.0 and every plugin is
/// rebuilt.
///
/// 0.22.1 (additive, a patch): `CredentialMount.netrc` (5, `string`), the
/// path of this credential's own netrc file. The host now merges every
/// `heph.auth.netrc` credential of one target into one netrc and points each
/// such mount's `NETRC` at it, so a target can hold two netrc credentials for
/// two hosts; a driver that attributes a host to a credential reads `netrc`
/// instead. A path, never material, and never hashed. An existing field's
/// meaning changes with it: on a 0.22.1 host a netrc mount's `env["NETRC"]`
/// is the target's merged file, no longer the credential's own (the same
/// entries with one netrc credential). The skew, both ways: a
/// 0.22.0 plugin ignores the field and reads `NETRC`, which is right for one
/// netrc credential, and for two finds every merged entry under each and
/// refuses the host as covered twice (fails closed); a 0.22.1 plugin on a
/// 0.22.0 host sees it absent and reads `NETRC`, which that host never
/// merges. No plugin must be rebuilt.
///
/// 0.22.0 (a break): errors cross typed. Every error crosses as its chain's
/// frames, never as joined text. `Error` moves to common.proto and loses
/// `message` (2) and `KIND_CANCELLED` / `KIND_CYCLE`: its `typed` oneof
/// carries the error's user-facing diagnostic (3), a `Cycle` with its path (8)
/// or a `Cancelled` (9), `frames` (6) the frames above it (the whole chain
/// without one) and `causes` (7) those below it. `GetError` is a oneof of
/// `NotFound` (6) and `Error` (7); `RunFailure` carries its error as
/// `Error error` (10) in place of `message` (1), and what failed after the
/// exit typed, never as a frame: `failure_out_not_kept` (8) and
/// `fixes_not_written` (9), which a failure may both carry, each why a
/// `repeated string` of its error's chain held to `frames`' caps. A `Diagnostic` (common.proto:
/// stage, message, location, snippet, hints, plugin, truncated,
/// `restates_source`) is decoded leniently: capped and escaped
/// (`Diagnostic::bounded`), a location whose file is empty, absolute or climbs
/// out with `..` dropped with a `debug!`, an unknown hint kind read as
/// `other`, and its stage and plugin set by the host to the failed call's and
/// the name it loaded the plugin under; nothing in it fails the decode or
/// reaches a hash. `restates_source` says the diagnostic says all of the error
/// under it, so the frames under it are not shown as its causes. A host
/// callback's cancel or cycle stays typed (E10): each executor callback
/// outcome, the supervisor's replies and a runner `prepare` reply carry the
/// error as an encoded `Error`, the one shape every seam error crosses in
/// (a layout change). Each comes back to the host as the plugin's error, so
/// none carries a host diagnostic typed: it crosses as its frame. A 0.21
/// plugin's error would decode as an empty chain, so `MIN_PLUGIN_ABI` rises to
/// 0.22.0 and every plugin is rebuilt. Every plugin the host now loads reads
/// `cancel_key` (0.19.1) and `log_capture` (0.21.1), so the host sends both
/// unconditionally and no longer checks the plugin's ABI for them;
/// `LOG_CAPTURE_SINCE` and `CANCEL_KEY_SINCE` are removed from this crate's
/// public API (an in-source break for a crate that named them). Where a
/// target was declared: `TargetSpec.source` (7), a `SpecSource`
/// (targetdef.proto: a workspace-relative file and the declaring call's start
/// and end line:col), says where the provider declared the target, for
/// diagnostics only: it never reaches a def, a run or a hash. The host decodes
/// it leniently: one whose file is empty, absolute, climbs out with `..` or
/// holds a control character, or whose span is incomplete, 0-based or
/// reversed, is dropped with a `debug!` and the spec kept; a provider that
/// sends none has diagnostics without a location. It travels provider to host
/// only: the host leaves it out of the `ParseRequest.target_spec` it sends a
/// driver, so no cdylib driver can hash it or carry it into a run. A cdylib's
/// tool exit: `RunOutFrame.exited` (8), sent by the SDK's foreground wait the
/// moment it reaps the tool of a run in the caller's terminal (INHERIT or
/// PTY), never after the run's token was cancelled. The host fires the run's
/// `Foreground::on_exit` on reading it, so a cdylib entrypoint closes the
/// window in which a signal after the tool's exit still read as cancelling it
/// (R27), as the builtin exec driver does. A run that sends none is marked
/// exited when it returns, as before. A cdylib's create entry can fail. A
/// create that returns an error, or panics (the SDK's `create_entry` catches
/// it), reports it in `PluginComponents.meta` as an encoded
/// `CreateMeta { error }` (envelope.proto), and the host fails the plugin's
/// load with it, exit 1, keeping none of the components. Before, a create
/// error was logged and an empty bundle returned (the workspace then failed
/// on "unknown driver"), and a panic was a non-unwinding abort. The struct's
/// layout is unchanged; the meaning of `meta` is new. With the minimum
/// raised, every plugin a host loads reports this way, so no host capability
/// gates it.
///
/// Also in 0.22.0: `Input.origin` (7, `InputOrigin`) says where the target
/// declared an input, for a failure of it to name. Display only, it reaches
/// no hash. Absent, `UNSPECIFIED` or a value the receiver does not know is
/// "not said": an unknown value never fails the decode, and a failure names
/// no option.
///
/// 0.21.3 (additive, a patch): host paths.
/// `RunResponse.host_paths` / `ManagedRunResponse.host_paths` (2, `repeated
/// string`) list the host paths a run's outputs name; the host stores them with
/// the cache entry and treats a local hit whose path is gone as a miss. The host
/// validates them on decode (absolute, normalized, UTF-8, at most 64) and
/// refuses the run otherwise. The skew, both ways: a 0.21.2 plugin sends no
/// list, as before; a 0.21.3 plugin on a 0.21.2 host has its list dropped. No
/// plugin must be rebuilt.
///
/// 0.21.2 (a patch): stabby 72.1.8 → 72.1.16. stabby's ABI is unchanged
/// (`abi=2.0.0` before and after) and no `#[stabby]` type, type report or
/// layout differs between the two releases' `stabby-abi` / `stabby-macros`
/// sources — the release fixes an unsound `Vec::try_drain` and replaces
/// `unwrap`s in the macros with messages. A plugin built on 72.1.8 produces the
/// same reports and keeps loading; no plugin must be rebuilt. The bump records
/// the pin change, which `scripts/abi-check.sh` cannot classify.
///
/// 0.21.1 (additive, a patch): run logs. `ManagedRunRequest.log_capture` (17,
/// `bool`) tells the plugin that the run's stdout / stderr writers are its log:
/// the host appends every `stdout_chunk` / `stderr_chunk` frame to the run's
/// live log, scrubs it and keeps it as the target's log, so the plugin writes
/// its log streams there and neither writes a log file nor returns one. Sent
/// only to a plugin at 0.21.1 or later, and only for a captured
/// run. The skew, both ways: a 0.21.0 plugin is never sent it and returns its
/// own log path as before, which the host imports (the returned file wins); a
/// 0.21.1 plugin on a 0.21.0 host sees it absent and writes its own log. No
/// plugin must be rebuilt. Behaviour a plugin author can see, on the same
/// host: the relay of `stdout_chunk` / `stderr_chunk` frames is bounded (a
/// few dozen chunks), the host stops reading the plugin's stream while it is
/// full, and a run's result waits until every relayed chunk reached the
/// run's sinks, so a sink that stops reading holds the run open.
///
/// 0.21.0 (a break): outputs from failed targets. `CODEGEN_MODE_IN_PLACE` (3)
/// changes meaning: it now also asks the host to write back what a run that
/// exited with a code from 1 to 127 left behind (`InPlace { write_on_failure:
/// true }`), and `CODEGEN_MODE_IN_PLACE_ON_SUCCESS` (4, appended) is what 3
/// meant before. `TargetDef.failure_outputs` (14) declares what a failed run
/// keeps for its diagnosis, and `RunFailure.write_back` (5) carries a failed
/// `in_place` run's fixes beside, never inside, its `artifacts`; both decode
/// empty when absent. An unknown codegen value stays a decode error. A 0.20
/// plugin's `IN_PLACE` never asked for a write-back on failure, so
/// `MIN_PLUGIN_ABI` rises to 0.21.0 and every plugin must be rebuilt. It is a
/// Rust source break too: `CodegenMode::InPlace` became the struct variant
/// `InPlace { write_on_failure }` and `CodegenMode` no longer derives
/// `SpecEnum`, so a plugin that matched `InPlace` or parsed the mode with
/// `SpecEnum` must change its code, not just rebuild.
///
/// Also in 0.21.0, a timed-out run says so across the seam:
/// `StableCancel::cancel_timed_out(cancel_key)`, appended after `cancel`, is
/// what the host sends instead of `cancel` for a run its `timeout` stopped,
/// and the plugin cancels that run's token as timed out
/// (`Cancellable::timed_out`). An id that is not a cancel key is a plain
/// cancel. A vtable change the 0.21.0 rebuild covers; no message changes.
/// `Cancellable` gains the required `timed_out()`, a source break for a
/// plugin that implements it.
///
/// 0.20.0 (a break): `ParamType.literal` (6, `string`, in the `kind` oneof) —
/// exactly one string (`ParamType::Literal`); a closed set, e.g. a `workdir`
/// or `format` field, is a `union` of them, so a cdylib's schema reaches the
/// LSP as `"a" | "b"` rather than `string`. A peer that predates the member
/// sees no `kind` and fails the whole schema's decode (`missing field
/// ParamType.kind`), so this is not additive. Types cross one way only, plugin
/// to host (driver and provider-state schemas, function signatures; the host
/// never sends one), so an old plugin on this host would still work — it
/// never sends a literal — but a new plugin on a 0.19 host would have every
/// schema carrying a literal refused, and a patch bump would let the 0.19 host
/// load it. `MIN_PLUGIN_ABI` rises to 0.20.0 as the convention requires (the
/// lane is one minor), and every plugin must be rebuilt.
///
/// 0.19.1 (additive, a patch): target timeouts. `TargetDef.timeout_ms` (13,
/// `uint64`) — how long the run may take; the host enforces it around the
/// driver's `run` (cancel, a grace period, then abandon). Absent is no limit; a
/// present 0 is refused. Never hashed.
///
/// A timeout cancels one run, but a cancel across the seam named the whole
/// request (`StableCancel::cancel(request_id)`, which every target of the
/// request shares), so it also gets `ManagedRunRequest.cancel_key` (16,
/// `string`): one key per run call, minted by the host and starting with
/// [`CANCEL_KEY_PREFIX`]. The plugin registers the run's token under it before
/// its `run` dispatch returns; the host cancels a run by its key alone, so a
/// timeout stops that run and no sibling. A request cancel still reaches every
/// run, since each run's own token is cancelled with the request.
///
/// The skew, both ways: a 0.19.0 plugin is sent no key and its runs are
/// cancelled by `request_id` as before; it cannot declare a timeout (its
/// `TargetDef` has no such field), so its runs are cancelled only with their
/// request, and the request-wide cancel is right. A 0.19.1 plugin on a 0.19.0
/// host gets no key and falls back to `request_id`, and its `timeout_ms` is
/// dropped at decode, so its targets run unbounded: accepted, by decision —
/// there is no host capability to refuse it on. No plugin must be rebuilt.
///
/// 0.19.0 (a break): the exec-runner seam says whether the target runs on a
/// terminal. `PrepareRequest` and `RunnerRequest` (`hexecrunner::wire`) end in
/// a `tty` byte, read into `RunnerCtx::tty`, so a runner that moves the target
/// behind another transport can hand a terminal through — a container runner
/// enters a `--shell` with its runtime's `exec -it`. The frames are hand-encoded
/// bytes, not prost, so there is no absent-field default: a 0.18 plugin's
/// runner would ignore this host's trailing byte and never see the flag (the
/// terminal silently missing, the bug this fixes), and a 0.18 plugin driver's
/// frame is truncated to this host. `MIN_PLUGIN_ABI` rises to 0.19.0 and every
/// plugin must be rebuilt.
///
/// 0.18.0 (a break): a run's terminal failure is one `RunFailure` in
/// `RunOutFrame`'s oneof (7) — message, exit status and the failure's
/// `artifacts` (4) together — replacing `string error` (4) and the out-of-oneof
/// `ExitStatus exit` (5), both reserved. `artifacts` carries what the failed
/// run left behind (normally its `log.txt`, type LOG), with or without an exit,
/// so a cdylib driver's failure renders its log tail the way an in-process
/// driver's does; the host decodes them leniently, dropping one that does not
/// decode and keeping the message and exit. A 0.17 peer would read a failure as
/// a stream with no terminal frame, so `MIN_PLUGIN_ABI` rises to 0.18.0 and
/// every plugin must be rebuilt.
///
/// 0.17.4 (additive, a patch): target resources. `TargetDef.resources` (12,
/// `map<string, string>`) — the pools a def reserves while it runs, each amount
/// as the target wrote it (`"0.5"`, `"2G"`), which the host parses in the
/// pool's unit at link; only declared pools present, a driver's advertised
/// cost among them. `ManagedRunRequest.allotment` (15, `map<string, string>`) — every pool the
/// host granted the run (`cpu` always), each amount rendered by its pool's unit,
/// which is what the driver substitutes for `${resource:<pool>}`; heph exports
/// no environment for it. The skew, both ways: a 0.17.3 plugin sends no
/// `resources`, so its defs decode empty and reserve one cpu, and ignores
/// `allotment`; a 0.17.4 plugin on a 0.17.3 host has its `resources` dropped
/// at decode (every def costs one cpu there, a custom-pool exclusion is lost)
/// and is sent an empty `allotment`, which means "told nothing" — a
/// `${resource:}` reference then fails its run. Neither is hashed. No plugin must be rebuilt; the SDK's Rust
/// source does change (`TargetDef` gains a field and is not `#[non_exhaustive]`,
/// so a struct literal without `..Default::default()` stops compiling).
///
/// 0.17.3 (additive, a patch): `EntrypointWorkdir.TREE_PACKAGE` (4), the
/// target's package dir in the real tree; `ROOT` (2) is renamed `TREE_ROOT` at
/// the same number. An older host refuses a def carrying the new value at
/// decode rather than running it somewhere else.
///
/// 0.17.2 (additive, a patch): a run on the host's PTY. `RUN_STDIO_PTY`,
/// `RunOptions.pty_slave_fd`, `Entrypoint.offers_pty`, and the `stopped` and
/// `cont` run frames. A driver offers it by setting the bit, so an old plugin is
/// never sent a slave.
///
/// 0.17.1 (additive, a patch): entrypoints. `TargetDef.entrypoint` (11) — a
/// driver declares a target invoked rather than built; `ManagedRunRequest.options`
/// (14) — the run's caller-side cwd, base env, args and stdio, sent only for a
/// def that declared one; `RunInFrame.signal` (4) — signals the host relays,
/// which makes the request stream live until the run's terminal frame;
/// `RunOutFrame.exit` (5), outside the oneof — the structured status beside an
/// `error`; and `CreateConfig.host_capabilities` (5), whose `entrypoints` bit
/// tells a plugin the host honours the attribute. Every field is absent from and
/// ignored by a 0.17.0 peer: an old plugin never declares one so is never sent
/// options, and a new plugin on an old host sees no capability bit and refuses
/// to declare one. No plugin must be rebuilt; the SDK's Rust source does change
/// (`RunRequest` is `#[non_exhaustive]`, built with `RunRequest::new`).
///
/// 0.17.0: the wire stays protobuf — same messages, same field numbers and
/// types — but the protos are edition 2024 with explicit presence on every
/// singular field, and the codegen is buffa instead of prost. A field the
/// sender did not set is now absent rather than its zero value, and the
/// decoders tell the two apart: a field the receiver cannot do without (an
/// addr's package and name, a spec's driver, a dep's `hash`, a def's cache
/// config, a request id, a create config's root) fails the decode with
/// `missing field Message.field`, and the old "zero means unknown" sentinels
/// (an empty listed driver, an empty declared driver, an empty hashout, an
/// unspecified log level) are spelled as absence. See `convert_stabby`'s module docs.
///
/// A present-but-empty `ListedFacts.driver` is the one message a 0.16 peer
/// could validly send that this host now rejects (it used to mean "unknown",
/// which is absence now).
///
/// A hard break, though stabby cannot see it: the frozen surface did not move,
/// and a 0.16 plugin's prost encoder omits every zero-valued field, which this
/// host would read as missing required fields. So 0.17.0 also adds the
/// load-time version check: the plugin exports `heph_plugin_abi_semver`, and
/// the host refuses a plugin that does not (it predates 0.17.0) or that reports
/// a version not matching `^`[`MIN_PLUGIN_ABI`] (`>=0.17.0, <0.18.0`) — once, at load, naming
/// the plugin and both versions — instead of failing each call with a bare
/// `missing field …`. Rebuild every plugin against this ABI, as for 0.16.0.
///
/// 0.16.0: functions belong to plugins, not providers — a hard break, every
/// plugin must be rebuilt. `PluginComponents` loses `provider_name` (the
/// manifest names the plugin) and gains `functions` (each one's metadata as
/// prost `FunctionDef` bytes, decoded once at load; bad metadata fails the load)
/// plus one `DynPluginFunctions` handle per plugin, dispatched by a new
/// `FunctionMethod` id. `heph_plugin_create` takes the engine's
/// `DynFunctionRegistry` per instance, so two engines in one process never see
/// each other's functions. `StableProvider::invoke_registry` is gone, and
/// `ProviderMethod` 5, 6 and 8 (`FUNCTIONS`, `CALL_FUNCTION`,
/// `SET_FUNCTION_REGISTRY`) are reserved. `CallRegisteredRequest.provider` is
/// renamed `plugin` (same number). A 0.15 plugin fails stabby's structural
/// check on the create entry, which the host reports as a plugin built against
/// a different heph ABI.
///
/// 0.15.0: a provider function can declare targets and provider-state, not just
/// return a value. `CallFunctionResponse` gained `declared_targets` /
/// `declared_states` (2, 3) and both call requests gained
/// `accepts_declarations`, which the *caller* sets to say it carries them back
/// to the package being evaluated. Additive wire fields, no frozen-surface
/// change — minor because the capability is the caller's to offer, and a callee
/// must reach it before declaring.
///
/// Skew fails closed, and on the flag rather than on this version: an older
/// caller sends no `accepts_declarations`, which decodes to `false`, and a
/// declaring function then fails the call rather than answering with its value
/// alone — prost would skip the declaration fields, so the caller would
/// otherwise build something other than what the author declared and hash it as
/// if intended. An older callee never declares, so a new caller's flag is
/// simply unread.
///
/// 0.14.0: new optional `heph_plugin_set_log_filter` entry, taking prost
/// `pb::LogFilter` bytes: the host's log filter in a shape any language can apply
/// (an ordered level enum, opaque target strings, longest prefix wins), so a
/// plugin drops events the host would discard instead of forwarding them all.
/// Additive like 0.4.0's supervisor entry: the host tolerates a plugin without the
/// symbol, and that plugin forwards everything, which the host still filters.
///
/// 0.13.0: `ListResponse` carries `ListedFacts facts = 4` — per entry, the
/// labels, driver and `has_codegen` the provider knows without `get`, each
/// field absent (unknown) or exact — and 0.11.0's `labels`/`labels_known` are
/// removed (`reserved 2, 3`; 0.11.0 was never released). `Matcher` gained a
/// `driver` arm (9), and the host now refuses a `Matcher` with no arm it knows
/// instead of reading it as an empty `Or`.
///
/// Both directions read as unknown, never as a prune: an old plugin sends no
/// `facts`, and a pre-0.13 host reads absent `labels_known` as unknown and
/// ignores field 4. A malformed `ListedFacts` fails that `ListResponse`, and so
/// the provider's `list`, loudly. Minor: no plugin must be rebuilt, but one must
/// be for its listings to decide queries. Caveat: a new plugin that sends a
/// `driver` matcher through the query callback to a pre-0.13 host is misread
/// there as an empty `Or`.
///
/// 0.12.0: `ManagedRunInput` gained `string hashout` — the input artifact's
/// hashout, the value the consumer's hashin folded in. A guest driver's
/// `content.hashout()` returned `""` before, so a driver deriving a value from
/// it (an image push's `${image_hashout}`) worked in-process and not in the cdylib.
/// Additive and cold-path (a prost wire field, no vtable change), so an old
/// plugin still loads.
///
/// Skew fails closed in both directions: an old host sends no hashout, and an
/// old plugin ignores it. A driver that reads it must refuse an empty one, as
/// the image push does. Minor, therefore.
///
/// 0.11.0: `ListResponse` gained `repeated string labels` and `bool
/// labels_known` — the labels `get` will give the target, so a label selector
/// decides membership from the listing instead of resolving every candidate's
/// spec. Additive and cold-path (prost wire fields, no vtable change), so an
/// old plugin still loads.
///
/// prost decodes an old plugin's absent `labels_known` as `false`, which the
/// host reads as "unknown" and resolves the spec exactly as before — never as
/// "this target has no labels", which would silently drop it from every label
/// selection. Minor, therefore: no plugin *must* be rebuilt, but one must be
/// to make label selection fast.
///
/// 0.10.0: deferred values. `RunRequest`/`ManagedRunRequest` gained
/// `map<string, string> deferred` — option values the host resolved from another
/// target's output — and `Schema` gained `bool accepts_deferred`. Additive and
/// cold-path on both counts.
///
/// The bump exists for the *schema* field rather than the map. A plugin built
/// before this feature carries an old `String` decoder that rejects nothing: it
/// would decode `"${read://infra:role-arn}"` as a literal, synthesize no edge,
/// never build the producer, and run the target with the reference **text** as
/// the value — exiting 0 if the tool tolerates it. Not cache poisoning (the two
/// plugins compute different `hashin`s, so neither serves the other's artifact),
/// but a silent wrong value regardless, and host/plugin skew is reachable today
/// since the cdylibs ship as separate artifacts pinned independently of the
/// binary.
///
/// prost decodes an absent `accepts_deferred` as `false`, so an old plugin's
/// schema makes the host refuse every reference in that driver's config at parse
/// — loudly, naming the driver — rather than letting one through. Minor,
/// therefore: no plugin *must* be rebuilt, but one must be to accept a reference.
///
/// 0.9.0: `RunRequest`/`ManagedRunRequest` gained `repeated CredentialMount
/// credentials` — identities the host resolved, acquired and materialized for the
/// run, which the driver applies as runtime environment, a PATH prefix, and a
/// redaction set for its output tee. Additive and cold-path (a prost wire field,
/// not a vtable change), so an old plugin still loads.
///
/// Minor, but with a sharper consequence than 0.8.0's if a plugin is *not*
/// rebuilt: an old driver drops the mounts and runs its target with no identity,
/// which either fails much later with a message from someone else's SDK or —
/// worse — succeeds against whatever ambient identity the host happened to have.
/// Nothing is silently wrong in the *cache*, because a credential contributes
/// nothing to any hash in either direction; what is lost is the identity itself.
/// Two things bound the exposure: a reference can only enter a definition through
/// the plugin's own parser, and a plugin old enough to drop the field rejects the
/// `credentials` attribute outright. Decoding on the plugin side is fallible and
/// never lossy for the same reason — unlike a scratch mount, a credential that
/// fails to decode is an error rather than a dropped mount.
///
/// 0.8.0: `RunRequest`/`ManagedRunRequest` gained `repeated ScratchMount
/// scratch` — persistent cache directories the host resolved, locked and created
/// for the run, which the driver symlinks into the sandbox and announces through
/// an env var. Additive and cold-path: it is a prost wire field, not a vtable
/// change, so an old plugin decodes a new host's request fine and simply ignores
/// the mounts. Its targets then run without a scratch, which costs a cold cache
/// and never a wrong build — the lock is keyed on a declaration the old plugin
/// cannot see, so there is no shared directory for it to race either. Minor,
/// therefore, not major: no plugin *must* be rebuilt, but one must be to mount a
/// scratch.
///
/// 0.5.0: `StableExecutor` gained a `states` method (fetch a package's provider
/// states for cross-subtree config resolution — the go variant `vp` lookup). A
/// new method on a `#[stabby::stabby]` vtable trait changes its type-report, so
/// this is a hard break: every plugin must be rebuilt against this ABI.
///
/// 0.4.0: new optional `heph_plugin_set_supervisor` entry (`StableSupervisor` /
/// `DynSupervisor`) so a plugin's children register with the host's process
/// supervisor. Additive: no existing vtable or struct changed, and the host
/// tolerates a plugin that does not export the symbol — a minor bump signalling
/// the new capability, not a break.
///
/// 0.3.0: `PluginComponents` gained a `hooks` field (a layout change to the
/// create-entry struct) for the Hook plugin kind — a hard break, so every plugin
/// must be rebuilt against this ABI.
pub const ABI_SEMVER: &str = "0.28.0";

/// The start of the ABI lane this host loads: a plugin is accepted iff its
/// version matches the caret requirement `^MIN_PLUGIN_ABI` — pre-1.0, one
/// minor (`^0.28.0` = `>=0.28.0, <0.29.0`). A patch is additive, so host and
/// plugin may differ in patch either way; a plugin from a later minor is a
/// break the host cannot know and is refused.
///
/// On every break, bump [`ABI_SEMVER`]'s minor and raise this to the new
/// `x.y.0` — a wire-only break such as 0.17.0's above all, since stabby's
/// structural check passes it and nothing but this check refuses the old
/// plugin. A test holds `ABI_SEMVER` inside `^MIN_PLUGIN_ABI`, so bumping one
/// without the other fails.
pub const MIN_PLUGIN_ABI: &str = "0.28.0";

/// [`ABI_SEMVER`], NUL-terminated: what a plugin's `heph_plugin_abi_semver`
/// entry returns a pointer to. Bumped with it; a test holds the two equal.
pub const ABI_SEMVER_C: &std::ffi::CStr = c"0.28.0";

/// The prefix of every `ManagedRunRequest.cancel_key`. A plugin sees cancels
/// for request ids and for run keys through the one `cancel` entry; one with
/// this prefix that names no run in flight is for a run that already ended,
/// and is dropped rather than parked as a request cancel for a later call.
/// Engine request ids (`req-{n}`) never start with it.
pub const CANCEL_KEY_PREFIX: &str = "heph-run-cancel:";

/// Decode a wire message from a trusted peer.
///
/// buffa's default decode budgets element memory at 32 MiB, charged at the
/// in-memory size of every repeated element; a legitimate `TargetDef` with
/// ~120k inputs (under 2 MB on the wire) exceeds it. Both sides of the seam
/// are heph's own code in one process, so the budget is lifted; the recursion
/// limit, which guards the stack rather than the heap, is kept. Every decode
/// across the seam goes through here.
pub fn decode<M: buffa::Message>(bytes: &[u8]) -> Result<M, buffa::DecodeError> {
    buffa::DecodeOptions::new()
        .with_element_memory_limit(usize::MAX)
        .decode_from_slice(bytes)
}

/// The `pb::Frame` a reply crosses the seam in: a unary reply, or one item of a
/// response stream. Both sides frame through here.
pub fn frame(body: pb::frame::Body) -> pb::Frame {
    pb::Frame {
        id: Some(0),
        body: Some(body),
        ..Default::default()
    }
}

/// A wire `pb::Error` of `kind` whose chain is one frame, `message`: a
/// panic's payload, or a text the sender wrote itself. An `anyhow::Error`
/// crosses as its frames instead (`convert_stabby::error_to_pb`).
pub fn wire_error(kind: pb::error::Kind, message: String) -> pb::Error {
    pb::Error {
        kind: Some(kind.into()),
        frames: vec![message],
        ..Default::default()
    }
}

/// A frame body failing the call with `message` (`Error{Other}`).
pub fn error_body(message: String) -> pb::frame::Body {
    pb::frame::Body::from(wire_error(pb::error::Kind::Other, message))
}
pub mod ability;
#[cfg(doctest)]
mod ability_refusals_tests;
pub mod agree;
pub mod capi;
pub mod chain;
pub mod codec;
pub mod convert;
pub mod convert_stabby;
pub mod feature;
pub mod ledger;
pub mod limits;
pub mod link;
pub mod op;
pub mod positions;
pub mod protocol;
pub mod records;
pub mod reshape;
#[cfg(doctest)]
mod reshape_refusals_tests;
pub mod secret;
pub mod session;
pub mod states_prefix;
pub mod vectors;

#[cfg(test)]
mod tests {
    #[test]
    fn the_c_version_is_the_version() {
        assert_eq!(super::ABI_SEMVER_C.to_str(), Ok(super::ABI_SEMVER));
    }
}
