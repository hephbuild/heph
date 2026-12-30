# Plugin ABI versioning

The in-process stable-ABI plugin transport (`plugin-stabby`) crosses the cdylib
boundary as native stabby vtables (hot path) + protobuf bytes (cold path, buffa
codegen, edition 2024 with explicit presence on every field). Host and
plugin are compiled separately and linked at load time. Two gates run at load,
in order:

1. **The version check** (since 0.17.0; see the convention below). The plugin exports
   `heph_plugin_abi_semver` — a plain C function returning its `ABI_SEMVER` as a
   `'static` NUL-terminated string, deliberately *not* a stabby export so it
   reads the same whatever layout either side has. The host reads it before
   calling anything else in the plugin and accepts exactly the versions
   matching the caret requirement `^MIN_PLUGIN_ABI` (`crates/plugin-abi/src/lib.rs`;
   pre-1.0, `^0.28.0` = `>=0.28.0, <0.29.0`), compared as semver. A plugin
   without the symbol predates 0.17.0 and is refused the same way. A plugin
   from a **later minor** is unsupported and refused: the host cannot know
   what that break changed. A later *patch* loads.
2. **stabby's `get_stabbied`**: it verifies the plugin's type report (every type
   reachable from `CreateFn`) against the host's and **hard-fails on any
   difference**.

## The convention: patch = additive, minor = break (pre-1.0)

From 0.17.0 on:

- An **additive** change — one every older and newer peer in the lane still
  reads correctly — bumps the **patch**. Host and plugin may then differ in
  patch either way.
- A **break** bumps the **minor** *and* raises `MIN_PLUGIN_ABI` to the new
  `x.y.0`, which takes every plugin from the old minor out of the lane. A unit
  test (`the_host_abi_is_in_its_own_lane`) holds `ABI_SEMVER` inside
  `^MIN_PLUGIN_ABI`, so bumping one without the other fails.

The 0.14.0 and 0.15.0 history entries (additive changes bumped as minors)
predate the convention, and the version check with it.

A **wire-only** break done in place cannot use the `ABI-BREAK-ACK` escape hatch
below: nothing would detect it — stabby's check passes, and without a minor bump
and a raised `MIN_PLUGIN_ABI` the version check passes too, so the old plugin
loads and fails (or misreads) call by call.

So the frozen stabby surface in `crates/plugin-stabby/src/abi.rs` must not drift
without `ABI_SEMVER` moving, and a break the structural check cannot see — a
**wire-only** break, like 0.17.0's — must also raise `MIN_PLUGIN_ABI` to the new
`x.y.0`, or the version check lets the old plugin through to fail call by call.

`scripts/abi-check.sh` (the `abi` job in `.github/workflows/heph.yml`, run on every
PR) enforces the first half mechanically: if the frozen surface changes without
`ABI_SEMVER` moving, the check fails. A `proto/plugin/v1/` edit only warns,
pointing here — whether it is additive or a break is the author's call.

## The dispatch model — most growth is additive, no bump

The cold surface is a **frozen generic dispatch**, not one vtable slot per RPC. A
method is a `pb::ProviderMethod` / `pb::DriverMethod` id carried over the fixed
`invoke*` slots; payloads are protobuf bytes. So **adding an RPC does NOT touch the
vtable**:

- New RPC = a new `ProviderMethod`/`DriverMethod` enum value + a new guest `match`
  arm. The type report is unchanged, so an older plugin still loads; it answers an
  unknown id with `Error{Unimplemented}` and the host falls back.
- New cold-path wire field, new `RunInFrame`/`RunOutFrame` oneof variant, new
  `pb::CreateConfig` field — all additive (protobuf decoders skip unknown
  fields), **provided the new field's absence reads as the safe default**. Every
  field has explicit presence, so an older peer's message simply lacks it: a
  field the receiver decodes as *required* (`missing field …` on `None`, see
  `plugin-abi`'s `convert_stabby` docs) fails every call from an older peer, and is a
  break, not an addition.

**None of these need a break** and none touch `abi.rs`. This additive lane is the
whole point of the dispatch collapse — grow capability without breaking old
plugins. Bump the **patch** to record the addition; `MIN_PLUGIN_ABI` stays, so
every plugin in the minor keeps loading.

## When `ABI_SEMVER` MUST take a breaking bump — the frozen surface changed

A break: the minor (pre-1.0; the major from 1.0) moves and `MIN_PLUGIN_ABI`
is raised to the new `x.y.0`.

Any change to the native stabby surface in `crates/plugin-stabby/src/abi.rs`, i.e.
anything `get_stabbied` would reject:

- Add, remove, reorder, or re-sign a method on a `#[stabby::stabby]` trait — the
  vtable slots: `StableProvider`, `StableManagedDriver` (the `invoke*` slots),
  `StableExecutor`, `StableItemStream`, `StableRead`, `StableArtifactContent`,
  `StableFunctionRegistry`, `StablePluginFunctions`, `StableMeta`, `StableCancel`,
  `StableHook`, `StableLogSink`, `StableSupervisor`, `StableRunnerHost`,
  `StableRunner`.
- Add, remove, or reorder a field on a `#[stabby::stabby]` struct: `StableAddr`,
  `StableArg`, `NoteDepOutcome`, `ResultOutcome`, `QueryOutcome`,
  `StatesOutcome`, `NamedDriver`, `NamedFunction`, `NamedHook`, `NamedRunner`,
  `PluginComponents`.
- Change a `dynptr!` / type-alias: `DynRead`, `DynArtifact`, `DynItemStream`,
  `DynExecutor`, `DynProvider`, `DynManagedDriver`, `DynFunctionRegistry`,
  `DynPluginFunctions`, `DynHook`, `DynLogSink`, `DynSupervisor`, `DynRunnerHost`,
  `DynRunner`.
- Change the shape `hexecrunner::wire` encodes (both directions —
  `PrepareRequest`/`PrepareReply` for a plugin calling the host,
  `RunnerRequest`/`RunnerReply` for the host calling a plugin's runner). It is not a stabby type — the
  `StableRunnerHost` method is bytes in, bytes out — so `get_stabbied` cannot
  reject a mismatch and a plugin would misparse a `prepare` instead of failing
  to load. It is frozen with this contract for exactly that reason.
- Rename or retype `CREATE_SYMBOL` or `CreateFn` — the entry point.
- Rename or retype `ABI_SEMVER_SYMBOL` / `AbiSemverFn` — never: the version
  entry is how every later host tells this plugin's ABI, so it stays a plain C
  `fn() -> *const c_char` for good.
- Any wire-only break (a field made required, a meaning changed) — and raise
  `MIN_PLUGIN_ABI` to the new version with it, since only the version check can
  refuse the old plugin at load.
- Rename or retype an optional load-time symbol: `SET_LOG_SINK_SYMBOL`,
  `SET_SUPERVISOR_SYMBOL`, `SET_RUNNER_HOST_SYMBOL`, `SET_LOG_FILTER_SYMBOL`.
  *Adding* one is additive — the host tolerates its absence — but changing one
  that exists is not.
- Change the meaning of `pb::LogFilter` (its level order, the longest-prefix
  match, or the forward-on-doubt rules in `common.proto`): it is bytes in, so
  like the `hexecrunner::wire` shape above nothing rejects a mismatch — a plugin
  would silently drop events the host wants. The same holds for the host's
  translation of its own filter into one: it must never send a narrower filter
  than it applies (`plain_directives` in
  `crates/plugin-runtime/src/logs.rs`, and the test beside it that checks it against `EnvFilter`).
- Change the `states_at` request (`plugin_abi::states_prefix`): the marker
  bytes `\0states_at\0`, what follows them, what the host answers, or the rule
  that a `states_under` prefix starting with a NUL is never a package path. It
  is a string in, so like the two shapes above nothing rejects a mismatch — the
  other side would report a package that declares nothing. Another marker is
  additive, under a `HostCapabilities` bit of its own.
- Change the `stabby` dependency to a release that changes stabby's own ABI, in
  any crate that links the boundary (`plugin-stabby`, `plugin-sdk`,
  `plugin-go-cdylib`). stabby's major version is its ABI (72.x is `abi=2.0.0`),
  and a new one reshapes the type reports `get_stabbied` compares, so every
  plugin built on the old one is refused.

  A stabby release that keeps its ABI (a 72.x patch whose changelog leaves
  `abi=` unchanged) is a **patch** bump, not a break: a `TypeReport` carries a
  type's name, module path, fields and invariant `version`, never the stabby
  crate version, so an unchanged layout produces the same reports and old
  plugins keep loading. Diff the two releases' `stabby-abi` and `stabby-macros`
  sources for any change to a `#[stabby]` type, a report or a layout before
  calling it one; if the reports did move after all, `get_stabbied` still
  refuses the plugin with the "different heph ABI" message rather than loading
  it. `scripts/abi-check.sh` cannot tell the two apart, so any pin change makes
  `ABI_SEMVER` move. 0.21.2 (stabby 72.1.8 → 72.1.16) is the precedent.

A **removed** or **renumbered** proto field (vs an added one) is wire-breaking →
also major — with one exception, below.

**Removing a field is minor only when its absence decodes to a safe
*meaning* in both directions** — not merely to bytes the other side can
skip. Skipping is what protobuf always does; the question is what the reader
then believes. Both must hold:

- the new side, reading an old peer that still sends the field, skips it and
  reads the rest as "unknown", never as a definite answer;
- the old peer, reading the new side's silence, takes the field's zero value,
  and that zero value means "unknown" in the old schema, never "no" or
  "empty".

The removed numbers and names are `reserved` so they are never reused. 0.13.0
is the case in point: it removes 0.11.0's `ListResponse.labels`/`labels_known`
(2, 3) in favour of `facts` (4). An old plugin's fields 2 and 3 are skipped and
`facts` is absent — unknown; a pre-0.13 host reads absent `labels_known` as
false — unknown, so it ignores the empty `labels`. Neither side ever reads the
other's silence as "no labels". A removal whose zero value means anything but
"unknown" to the old peer — a bare `repeated` read as "none", a `bool` read as
"no" — is major. `plugin-abi`'s `removed_labels_decode_as_unknown_on_a_0_11_host`
pins this case.

## A new capability the *caller* must offer: a flag, pointed so zero means "no"

A field added to a reply is skipped by a reader that predates it — silently, and
with nothing to notice. That is harmless for a value the old reader never needed
(0.12.0's `hashout`) and wrong for one it was supposed to act on: 0.15.0's
`declared_targets`/`declared_states`, a declaring provider function's targets,
would have been dropped by an old host and the build configured as if the author
had declared nothing, hashed as if intended.

So the capability is advertised by the **caller**, on the request
(`accepts_declarations`), and the producing side tests the flag rather than a
version. Point the flag so the proto3 zero value is the *refusal*: absent means
"I cannot carry these", which is exactly what an older caller means by not
sending it. The callee then fails loudly instead of answering with a reply the
caller would misread. The mirror image — a flag whose zero means "yes, go ahead"
— reintroduces the silent drop, and is wrong however it reads in the field name.
`plugin-abi`'s `a_declaration_crosses_whole_or_not_at_all` and
`an_absent_accepts_declarations_reads_as_refusal` pin both halves.

Minor, not major: nothing frozen moved and no old pairing breaks, but a callee
must reach the version before it can declare.

An **unknown `Matcher` arm** is a decode error on the host (since 0.13.0), not a
silent `Or[]`: a plugin built against a newer schema fails the call loudly
instead of matching nothing, or everything under `Not`. An old host still
reads a new arm as an empty matcher (its decoder leaves the `oneof` unset); that is
why a new arm is a bump the host must reach before plugins send it (a minor
before 0.17.0; under the convention, a patch — though a plugin a patch ahead of
its host can then send an arm that host misreads, so a new arm is safer as a
break).

## A new optional load-time symbol: an additive bump

Adding a `SET_*_SYMBOL` (0.4.0 the supervisor, 0.14.0 the log filter) edits
`abi.rs`, so `scripts/abi-check.sh` wants `ABI_SEMVER` to move — but an additive
bump (a **patch**, since 0.17.0; those two were minors) is enough, because each
pairing still works: a new host skips a symbol an old
plugin lacks (`get_stabbied` errs, the call is skipped), an old host never
looks for a new plugin's extra export, and the plugin must behave sensibly
without the call (the log filter: forward everything).

## What does NOT require a bump

- A new `ProviderMethod`/`DriverMethod` id + guest arm, a new proto field/variant —
  the additive lane above.
- Comments / doc changes with no layout effect.
- Host-only (`crate::host`) or guest-only (`crate::guest`, `plugin-sdk/serve`)
  adapter internals that don't touch the shared `abi` types.
- Engine-internal types that never cross the seam.

## Intentional breaks (pre-1.0)

Below 1.0 the contract may be redefined in place without bumping (no plugins are
released against it). To land a frozen-surface change without moving `ABI_SEMVER`,
put `ABI-BREAK-ACK: <reason>` in a commit message on the PR — the guard treats that
as an acknowledged break and passes. (Past 1.0, bump instead.)

This covers only a break stabby's structural check will refuse anyway. A
**wire-only** break cannot be landed in place: nothing would detect it, so it
always takes the minor bump and the raised `MIN_PLUGIN_ABI`.

When in doubt, bump. A false bump is cheap; a missed real break ships a host/plugin
pair that mismatches at load and aborts the plugin.

## A refused plugin says why

A plugin from an ABI the host does not load is refused once, at load, naming
the plugin and both versions: "plugin <path> was built against a different heph
ABI (plugin <its version>; host <ABI_SEMVER>, which loads ^<MIN_PLUGIN_ABI>);
rebuild it against this heph, or reinstall plugins from
the same release as this heph" — "it reports no ABI version, so it predates
0.17.0" for a plugin without the symbol. A plugin whose version is accepted but
whose create entry still mismatches is not an abort either: the host wraps
`get_stabbied`'s failure as "… different heph ABI (host <ABI_SEMVER>); rebuild it
against this heph, …". An *optional* entry
(`SET_*_SYMBOL`) the plugin exports with a mismatched type is skipped with a
`warn!` naming the symbol — only a plugin that does not export it at all is
skipped in silence.

## History of breaks

- **0.28.0** (break, vtable) — `ctx.asset`. `StableFunctionRegistry`, the
  per-instance host handle `heph_plugin_create` receives, gains
  `asset(name, cancel_key) -> AssetTree` (the calling plugin's asset, fetched
  once per engine if lazy; blocks the calling plugin thread) and
  `cancel_asset(cancel_key)` (releases a blocked call whose caller was
  cancelled), appended after its existing methods, so the slots up to 0.27.1
  keep their order. `AssetTree { root, files: [AssetFile], error }` and
  `AssetFile { relpath, sha256, executable }` hold only `SString`, `SVec` and
  `bool`. `CreateFn`'s Rust signature is unchanged, but its stabby layout
  report changes with the vtable, so `get_stabbied` refuses a 0.27 plugin as
  the semver check already does. `CreateConfig.name` (4) becomes normative:
  the SDK's `plugin_file` builds addresses from it. `MIN_PLUGIN_ABI` rises to
  0.28.0 and every plugin is rebuilt — BREAKING for third-party plugins. The
  version skews 0.27.1, 0.26.2 and 0.26.1 describe below cannot arise in this
  lane: every host and plugin in it has all three.
- **0.27.1** (additive patch) — `CacheConfig.dependents_key`, what a target's
  dependents are keyed on (`cache.key_on = "inputs"`). An older host drops it
  and keys them on the real output hashes; an older plugin sends none, which
  means the same. An unknown value is read as absent; `PUBLISHED_HASHOUT` is
  reserved and refused. Also `INPUT_ORIGIN_DRIVER`, an input the driver adds
  itself, read as unspecified by an older peer.
- **0.27.0** (break, meaning) — `Input.origin_id` is keyed as it is.
  - The id says where the run reads the input, and the host binds its bytes in
    the target's cache key. The rules it must keep are on
    `driver::targetdef::Input::origin_id`.
  - stabby's check cannot see it, and nothing on the wire tells an id made to
    the rules from an older one, so `MIN_PLUGIN_ABI` rises to 0.27.0 and every
    plugin must be rebuilt. Rebuilding asserts that the plugin's ids keep the
    rules.
  - An input with no `origin_id` is refused, from `parse` and from
    `apply_transitive`. So is an input merged from a `transitive` under an id
    that one of the target's own inputs has.

- **0.26.2** (additive patch) — `ProviderExecutor::states_at`, the states one
  package declares, crosses the seam. A plugin that knows the declaring package
  had only `states_under` to ask with, which evaluates every BUILD file below it
  and fails on a broken one.
  - **The request.** `StableExecutor` is unchanged. A `states_under` call whose
    `prefix` is the 11 bytes `\0states_at\0` (`00 73 74 61 74 65 73 5f 61 74 00`)
    followed by the package path, in UTF-8 and with no NUL in it (nothing for the
    root package), asks for the states of that package only: neither its subtree
    nor its ancestry. Like `states_under`, it registers no dep edge.
    `plugin_abi::states_prefix` is the one encoder and decoder.
  - **The capability.** The host announces that it answers one:
    `HostCapabilities.states_at` (2; absent reads as no). A plugin sends the
    request only then, since an older host takes it for a package path and
    answers an empty success.
  - **The reserved space.** Every prefix starting with a NUL is reserved: the
    host answers one it does not know with an error, never an empty success. A
    plugin's own `states_under` never forwards one, and `states_at` never
    encodes a package holding a NUL: both answer no states. A package's text can
    be a user's (a Go `vp=` argument), which must not pick the request.
  - **Pairings.** Old plugin, new host: the plugin sends `states_under` with the
    package, as before. New plugin, old host: no capability, so the plugin calls
    `states_under` and keeps that package's states. Both give the right answer
    but still evaluate the whole subtree, and still fail on an unrelated broken
    file in it. Both new: a `states_at` call evaluates that one package.
  - `MIN_PLUGIN_ABI` stays 0.26.0 and no plugin must be rebuilt. To get the fast
    path a plugin must be rebuilt **and** call `states_at`: a `states_under` call
    still walks the subtree. A plugin's own `ProviderExecutor` that wraps the
    guest's must forward `states_at`, or it silently gets the trait's default,
    the subtree walk.
  - The encoding is **frozen** and wire-only: stabby's structural check cannot
    see it (it is listed with the other such shapes above).
- **0.26.1** (additive patch) — a runner ref keeps its `|group`. The
  exec-runner seam's `PrepareRequest.addr` is the runner ref as the target
  declared it and may now carry `|group`; the host decodes it as a target
  ref and refuses one with a group, since a runner is read whole. Skew either
  way is safe: an older cdylib sends the bare address and never trips the
  host's check (expansion still refuses the `|group`), and an older host
  fails to parse a `|group` from a newer cdylib, a refusal as well. A dep's
  name (`Input.dep_name` on the Rust type) has no wire field: only in-process
  drivers name deps, and `target_def_to_pb` refuses a named input rather than
  drop the name.
- **0.26.0** (break, layout) — remote cache backends, and a presenter's
  HTTP listener.
  `PluginComponents` gains `cache_backends` (`NamedBackend`: a
  `StableCacheBackend` under its local name). Three frozen methods, each a
  dispatch on a method id: `call`, synchronous, for `BACKEND_DECLARATION`
  (1, read once at load) and `BACKEND_CLOSE` (2, so the host drops an
  instance without an executor); `open`, a future taking a
  `StableBackendContext` that the plugin owns for the instance's life and
  answering `{id, remedy}`; and `invoke`, a future for the per-instance
  operations `BACKEND_GET_TO_FILE`, `BACKEND_PUT_FROM_FILE`,
  `BACKEND_READ_SMALL`, `BACKEND_WRITE_SMALL`, `BACKEND_EXISTS`,
  `BACKEND_LIST_NAMES` (3–8). The context answers one call,
  `CONTEXT_MATERIAL` (the cache credential's material as JSON, fetched on
  the host's runtime), and every call errors once its instance is closed.
  `open`'s request (`OpenRequest`) carries the host's whole process
  environment in `env`, its non-UTF-8 pairs left out: a backend reads no
  environment of its own, so whatever secrets the host's environment holds
  reach every backend plugin it opens. Its `options` is an opaque
  string map of the cache's backend settings (`.hephconfig`'s `endpoint`
  and `region` reach it as the options `endpoint` and `region`); a backend
  refuses a key it does not know. The declaration (`BackendDecl`) carries
  the `schemes` the backend serves, the material kinds a cache credential
  may have (`accepts`, registered kind names in order of preference; the
  host refuses a credential of any other kind before its material reaches
  the backend), its `env_namespace` and `kind_label`, and
  `https_hosts`: the host suffixes the backend's store answers on behind
  `https://`, each with rewrite rules (a host pattern, a URI template on
  one of the backend's schemes, option templates), so the host refuses a
  plain HTTP cache on such a host with the URI the backend writes it as.
  A presenter's `MaterialKindDecl` gains `aliases` (other spellings of a
  field, by its canonical name; absent reads as none), which the host's
  kind check and every reader of the field honour.
  In the same version (it was never released apart): `PresenterDecl` gains
  `listener` (`ListenerDecl`: the request `headers` the host forwards, by
  name, whether it forwards the `body`, at most 64 KiB, and an
  `unreachable_hint` the host appends to its warning for a consumer that
  runs through a runner; left out of the JSON when unset, absent reads as
  none). For each credential presented
  through such a presenter as a helper, the host binds `127.0.0.1` on a
  kernel-picked port for the run's life and hands `present` a
  `ListenerHandle` in `PresentRequest.listener` (the address and a secret
  minted per listener; absent reads as none, and a presenter that declares
  a listener refuses then); each request goes first to the presenter method
  `PRESENTER_ADMIT` (8): a `ServeRequest` with no material (method, path,
  query, the declared headers, the body when declared, the listener's
  secret, the presenter's config) answered by an `Admission` (`"admit"`, or
  `{"refuse": ServeResponse}`, written back without fetching any material);
  an error, a guest SDK that predates the method included, is a 500 with
  nothing fetched. Only an admitted request goes to `PRESENTER_SERVE` (7):
  the same `ServeRequest` with the current material or why there is none,
  answered by a `ServeResponse` (status, headers, body). Method ids and
  serde-default fields, not a layout of their own.
  `StableRunner` gains `route_to_client` (async, after
  `pins_presented_files`; asked per run, at run time): how a process inside
  a target run through the runner reaches an endpoint heph serves on this
  host (a listener on its loopback, the helper socket). The request is an
  encoded `hexecrunner::wire::RouteRequest` (the runner's addr, fingerprint,
  config, and the endpoint: a tag byte, then its fields), the reply an
  encoded `ClientRoute` (`direct`, or `unreachable` with the runner's
  reason). An endpoint or reply tag a side does not know, a truncated
  frame, or a guest that does not answer reads as unreachable, and the host
  refuses the run before its command starts. A layout change of the
  runner's vtable.
  Also in the same version (decision D-S1): a source that signs in itself.
  Source ids `SOURCE_SIGN_IN` (4, `call`, at parse: the config → an optional
  `SignInDecl`, an error being the declaration's, never "no sign-in") and
  `SOURCE_LOGIN` (5, `invoke`: `[config, LoginRequest]` → `SignInReport`,
  which gains a serde-default `token_expires`) and `SOURCE_SIGN_IN_STATUS`
  (6, `invoke`: the config → `SignInStatus`, read by `heph auth status`, its
  context the probe's); context ids `CONTEXT_STATE_DIR` (6, `call`), `CONTEXT_STATE_READ` (7),
  `CONTEXT_STATE_WRITE` (8, bytes as base64), `CONTEXT_CHOICE` (9),
  `CONTEXT_RUN_INTERACTIVE` (10), `CONTEXT_CHOOSE` (11) and
  `CONTEXT_STATE_REMOVE` (12), the waiting ones served by the loop in the
  host's source `invoke`, as `CONTEXT_RUN_COMMAND` is. Ids 10 and 11 answer a
  typed refusal outside `SOURCE_LOGIN`, and any host refusal ends the source
  call with that error. `Acquired::NeedsLogin` gains a serde-default
  `reason`. There is no "unknown method" fallback: `MIN_PLUGIN_ABI` is
  0.26.0, so every plugin that loads dispatches id 4. The fold holds only on
  three conditions: (i) the layers that add these ids reach master in the same
  atomic stack merge as the rest of 0.26.0, since a layer landing alone would
  make two indistinguishable "0.26.0" builds (if that breaks, this becomes
  0.26.1 with a typed `signs_in` capability on the source declaration, read at
  load, absent = false); (ii) this entry lists ids 4–12; (iii) `abi-check`
  passes only because its base is master's 0.24.0, which is not an exemption.
  Every request and reply struct
  (`OpenRequest`, `BackendDecl`, the `wire` structs) reads a missing field
  as its default, so a field added in a patch decodes at both ends.
  Requests are serde-JSON of `hplugin::cache_backend::wire`; replies a
  `backend_wire` envelope: tag 0 and the answer, or tag 1, a 4-byte
  little-endian failure kind (0 other, 1 refused credential, 2 an operation
  the host's credential skipped; zero, unknown or missing reads as other)
  and a `plugin.v1.Error`. A skip goes out as `CONTEXT_MATERIAL`'s failure
  and comes back on the op's: the host keeps it out of the cache's breaker
  by that kind alone. A small object
  crosses as raw bytes: `READ_SMALL`'s answer is a present byte and the
  bytes, `WRITE_SMALL`'s request a 4-byte header length, the JSON header and
  the bytes. A layout change to the component bundle, so `MIN_PLUGIN_ABI`
  rises to 0.26.0 and every plugin is rebuilt — BREAKING for third-party
  plugins.
- **0.25.1** (additive patch) — a local cache max age.
  `CacheConfig.max_age_local_ms` (4, `uint64`, optional) is how old a
  target's local cache entry may be and still hit; absent is no max age, a
  present 0 is refused at decode. Never hashed. A 0.25.0 plugin sends none,
  so its targets have no max age, as before. A 0.25.1 plugin on a 0.25.0
  host has it dropped at decode, so the target's local entry hits forever;
  its `remote_enabled` is already false (the SDK lowers a max age to remote
  off), so no remote hit brings back a stale entry on either host. No
  plugin must be rebuilt.
- **0.25.0** (break, layout) — credential presenters and source kinds.
  `PluginComponents` gains `presenters` (`NamedPresenter`: a
  `StableCredentialPresenter` under its local name) and `sources`
  (`NamedSource`: a `StableCredentialSource`). Both are a frozen
  `invoke(method, bytes)` dispatch: the request is serde-JSON of the
  `hplugin::credential` type, the reply a `credential_wire` envelope (tag 0
  and the JSON answer, or tag 1 and a `plugin.v1.Error`), and an unknown
  method id answers an error naming it, so a new method is a new id and no
  layout change. Presenter methods `PRESENTER_DECLARATION` (read once, at
  load), `PRESENTER_PRESENT`, `PRESENTER_REQUIRES`, `PRESENTER_MERGE`,
  `PRESENTER_RESPOND` (1–5), and `PRESENTER_CHECK` (6, at parse: a
  `CheckRequest` in, the `Vec<Claim>` the presentation makes on a consumer
  out), synchronous. The declaration (`PresenterDecl`) carries what the
  presenter renders (`env`, `files`, `subdir`, `config_keys`,
  `merged_files`, `shims`, `credential_shims`, `accepts`, `responds`,
  `reads_request`, `templated`) and what its plugin declares through it.
  A `credential_shims` name is written per credential as
  `hplugin::credential::credential_shim(name, address)` (`<name>-<12 hex>`),
  which the host checks the render against, so a document merged across
  one consumer's credentials can point each entry at its own credential's
  shim; a presenter with a `subdir` has its `merged_files` written there,
  once per consumer (`oci.docker`'s `docker/config.json`). And the material
  `kinds` it knows, `content_selectors`, `env_prefixes` and `owned_names`
  it reserves, and its claim rules (`uniform_claims`, `env_claim`). It
  also carries `helper_fields`: the settings a helper naming the presenter
  takes, each `{"name", "ty"}` with `ty` one of `"string"`, `"bool"`,
  `"int"`, `"strings"` or `{"one_of": [...]}` (a serde default: absent is
  none), from which the host types a presentation's `helper`. An `accepts`
  entry (an `AcceptedField`, also `PRESENTER_REQUIRES`' answer) may carry a
  `hint` (a serde default, absent when unset): what the declaration can set
  instead of yielding the field, which ends the kind check's refusal. And
  `ParamType.kind` gains `named` (7, a `Named` of `name` and `fallback`,
  both required): a type the host defines by name once every plugin has
  registered (a presentation's `helper` is `credential.helper`), standing
  for `fallback` until then; a peer that predates it sees no `kind` and
  fails the decode.
  `PluginComponents` also gains `credential_decl`: serde-JSON of a
  `PluginCredentialDecl`, what the plugin declares as a whole, presenters
  or not (empty bytes for none; undecodable bytes fail the load): its
  `ci_detectors` (`CiDetector`: name, variable, optional value) and
  `id_token_providers` (`IdTokenProvider`: a local name, referenced as
  `<plugin>.<name>` in `heph.auth.oidc("<plugin>.<name>", …)`, and the
  plugin function that mints for it; an older declaration's `available`
  rules are ignored when it decodes, since a provider is only ever named, so
  the JSON stays readable both ways and the layout, hence the ABI version,
  is unchanged).
  The host refuses a clash with any registered
  declaration, whichever loaded first. Source methods
  `SOURCE_YIELDS` (1, synchronous, at parse; the request is
  `[config, kinds]`, the source's config and every registered
  `MaterialKindDecl`), `SOURCE_PROBE` and `SOURCE_ACQUIRE` (2, 3), which
  get a `StableSourceContext` the host answers: `CONTEXT_ROOT`,
  `CONTEXT_ENV`, `CONTEXT_KINDS` (5, the registered kinds; synchronous),
  `CONTEXT_RESOLVES`, `CONTEXT_RUN_COMMAND`
  (waited on; a command runs through the host's exec runner). The host
  registers a cdylib's presenters and sources exactly as a builtin's, with
  the same declaration and render checks. A layout change to the component
  bundle, so `MIN_PLUGIN_ABI` rises to 0.25.0 and every plugin is rebuilt —
  BREAKING for third-party plugins.
- **0.24.0** (break, wire) — attached targets. `GetResponse.meta` (2, a
  `TargetMeta`: doc, params with optional defaults, attach entries as
  declared, listed args, and `endpoints` (6, `EndpointDecl`: name,
  protocol, port, program)), `ListedFacts.attach_hint` (4) and `family`
  (5), `DeclaredTarget`'s `doc`/`params`/`attach` (7–9) and `endpoints`
  (11), and
  `SchemaField.deferred` (5), and the sync metadatum
  `PROVIDER_METHOD_ADDRESS_ARGS` (10, a `StringSet`: the provider's address
  args, which the host reads once at load and checks every address against
  at `get`; empty = none). The host rebuilds a plugin's meta as its
  declaration and checks it at decode with the check BUILD evaluation runs;
  an invalid one fails the `get` naming the target. `endpoint` joins the deferred kinds
  a cdylib's decoder knows: `${endpoint:<name>}` is claimed in a deferrable
  field and rendered at run from `RunRequest.endpoints`. A break rather than a
  patch: an old host would skip `meta` and run a family as an ordinary
  target. `MIN_PLUGIN_ABI` rises to 0.24.0 and every plugin is rebuilt —
  BREAKING for third-party plugins.
- **0.23.0** (break, wire semantics) — `${runtime_read://pkg:name}`. The
  wire gains `INPUT_ORIGIN_RUNTIME_READ` (10), display only (an older peer
  reads it as `UNSPECIFIED`). The break is the reference kind itself: each
  cdylib compiles in its own copy of `hcore::template::DEFERRED_KINDS`, which
  its spec decoder and its managed run's `complete_deferred` consult, so a
  0.22 plugin would pass `${runtime_read://…}` through a plain `String` field
  as literal text, or leave it unsubstituted in a field that needs the
  sandbox. `MIN_PLUGIN_ABI` rises to 0.23.0 and every plugin is rebuilt.
- **0.22.1** (additive patch) — merged netrc. `CredentialMount.netrc` (5,
  `string`) is the path of this credential's own netrc file. The host merges
  every `heph.auth.netrc` credential of one target into one netrc that each
  such mount's `NETRC` points at, so a driver attributing a host to one
  credential (`http_fetch`) reads `netrc` instead. A path, never material, and
  never hashed. An existing field's meaning changes with it: on a 0.22.1
  host a netrc mount's `env["NETRC"]` is the target's merged file, no longer
  the credential's own (the same entries with one netrc credential). An older
  plugin reads `NETRC`: right for one netrc
  credential, and for two it refuses the host as covered twice (fails
  closed). A newer plugin on an older host sees the field absent and reads
  `NETRC`, which that host never merges. No plugin must be rebuilt.
- **0.22.0** (break, layout and wire) — every error crosses the seam as its
  chain's frames, never as joined text, and a host callback's cancel or cycle
  stays typed (E10):
  - `Error` (now in common.proto) loses `message` (2) and the kinds
    `KIND_CANCELLED` / `KIND_CYCLE`. Its `oneof typed` carries the typed
    error the chain holds, which crosses as itself and never also as a
    frame: the `Diagnostic` (3), a `Cycle { repeated Addr path }` (8) or a
    `Cancelled {}` (9). `frames` (6) are the frames above it, outermost
    first, and the whole chain when `typed` is absent; `causes` (7) are the
    frames below it. Each is one error's own text, an empty one included:
    nothing is joined, split, trimmed or matched against another error's
    text. The receiver rebuilds the chain from them, capped and escaped, and
    builds its `CancelledError` / `CycleError` from the arm, never from a
    frame. A cycle path over 1024 addresses, or with one that does not
    decode, crosses as a path-less cycle.
  - What the receiver keeps of a chain, whichever side sent it and over
    whichever carrier (an `Error` in a frame, or one encoded alone in a
    callback outcome, a supervisor's or a runner's reply, a `CreateMeta`):
    every decode ends in one rebuild
    (`convert_stabby::rebuild_chain`), which holds each list (`frames`, `causes`)
    to `CHAIN_FRAMES_CAP` (64). A longer list keeps its 32 outermost and 32
    innermost frames, with a typed `hplugin::error::FramesElided { count }`
    frame between them (`… N frames elided`). The texts come to at most
    `CHAIN_BYTES_CAP` (256 KiB, a log tail's cap) in all; over it, each text
    is cut to an equal share, marked `…`. A `hexecrunner::wire` reply whose
    error length is larger than its bytes could hold is refused before
    anything is allocated, and encoded bytes that do not decode are an error
    that says so, never a success. An error with no frame and no typed arm is
    never a success,
    nor an empty text: it rebuilds as `convert_stabby::UNSPECIFIED_ERROR`
    ("unspecified error: the plugin seam carried no text"). A sender needs
    nothing of this; it is how a host or an SDK of this version reads what
    the other side sent.
  - `GetError` is `oneof outcome { NotFound not_found = 6; Error error = 7 }`,
    with its old `kind` and `message` (1, 2) gone. An absent outcome is an
    error, never a not-found, and a cycle that names no path is read as one
    through the requested address, as before.
  - `RunFailure` carries its error as `Error error` (10), in place of
    `message` (1).
  - A run's failure says what failed after the process's exit typed, in
    two fields a failure may both carry: `failure_out_not_kept` (8, the
    `failure_out not kept: <why>` context's why) and `fixes_not_written`
    (9, a `FixesNotWritten` of kind `REFUSED` or `WRITE_FAILED` and its
    `why`). Each why is a `repeated string`: the error's chain, one error's
    own text per frame, outermost first, as `Error.frames` carries a chain,
    and the host holds it to `Error.frames`' caps (frame count, with an
    elided frame, and bytes); a receiver joins the frames only to print.
    The SDK fills them from the same `FailureOutNotKept` and
    `FixesNotWrittenWhy` contexts a builtin driver joins, and leaves those
    frames out of the error's `frames` and `causes` (a typed downcast). The
    host puts them back over the rebuilt error as those contexts, so a
    cdylib driver's after-exit failure gets its lines of their own as a
    builtin's does, each fact said once (U43). An absent, unspecified or
    unknown kind is a fact of no known kind, which the record tells in its
    generic row with the cause `unknown`; it keeps its `why`, which is why
    `FixesNotWritten` is a kind and one chain, not a oneof. An absent
    field, or a why with no frame, is no fact. Error text only, never hashed.
  - A `Diagnostic` (common.proto: stage, message, location, snippet, hints,
    plugin, truncated, `restates_source`) is the typed arm of an `Error`.
    The host decodes it leniently: every text capped and escaped, a location
    whose file is empty, absolute or climbs out with `..` dropped (the rest
    kept), an unknown hint kind read as `other`, and its stage and plugin
    set by the host to the failed call's and the name it loaded the plugin
    under. Nothing in it fails a decode or reaches a hash.
    `restates_source` (8) says the diagnostic says all of the error under
    it, so the host shows none of the frames under it as its causes.
  - The four executor callback outcomes (`NoteDepOutcome`, `ResultOutcome`,
    `QueryOutcome`, `StatesOutcome`) are `{ ok, error, <payload> }`, their
    `cycle`, `cancelled` and `message` fields gone: `error` (`SVec<u8>`,
    empty when `ok`) is a protobuf-encoded `Error`, decoded as any wire
    error is, so a cycle (with the host's whole ring as its path) and a
    cancel cross as themselves. A host diagnostic is not sent typed through
    a callback: the guest names the callback in a diagnostic of its own,
    with the host's chain as its causes. A cycle whose path is not kept is
    one through the asked address for `note_dep` / `result`.
  - The supervisor's `track`, `untrack` and `register_fuse_root` reply with
    an encoded `Error` (`SVec<u8>`, empty on success), and a runner's
    `PrepareReply::Err` / `RunnerReply::Err` carry an encoded `Error` (its
    length, then its bytes; opaque to `hexecrunner`). The host's replies
    (the supervisor's, `PrepareReply::Err`) come back to it as the plugin's
    error, so they follow the callbacks' rule: a cancel or a cycle typed, a
    host diagnostic as its frame, never typed. `RunnerReply::Err` is a
    plugin runner's own error and carries its diagnostic typed.
  - (#697) `Input.origin` (7, enum `InputOrigin`): where the target declared
    the input (`deps`, `runtime_deps`, `hash_deps`, `tools`, `scratch`,
    `credentials`, `${read://}`, `${src://}`, `runner`), set by whoever builds
    the input and read by blame to name the option a missing dep was declared
    in. Absent or `UNSPECIFIED` is "not said" (blame names no option, and
    never shows or parses `origin_id`), and so is a value the receiver does
    not know: it never
    fails the decode of the def it rides on. Display only: it reaches no
    hash, and the serialized def skips it.
  - Where a target was declared: `TargetSpec.source` (7) carries a
    `SpecSource` (targetdef.proto): a workspace-relative file and the
    declaring call's start and end line:col. Diagnostics only: it never
    reaches a def, a run or a hash (the in-process `TargetSpec.source` is
    `#[serde(skip)]`, and its type has no `Hash`). The host decodes it
    leniently: a file that is empty, absolute, contains `..` or holds a
    control character, or a span that is incomplete, 0-based or reversed, is
    dropped and the spec kept. A provider that sends none has diagnostics
    without a location. The field travels from a provider to the host only:
    the host clears it from the spec in a parse request to a cdylib driver.
    In source, it is a break for an out-of-tree plugin crate: a
    `TargetSpec { .. }` literal needs `source` (or `..Default::default()`),
    and `MissingDep` gained `at`.
  - A cdylib's tool exit: `RunOutFrame.exited` (8) is sent by the SDK's
    foreground wait (`plugin_sdk::foreground`, reached through
    `ForegroundCommand::with_foreground`) the moment it reaps the tool of a
    run in the caller's terminal, unless the run's token was cancelled. The
    host fires the run's exit hook on reading it, so a cdylib entrypoint is
    marked exited at the reap, as the builtin exec driver is (R27), not when
    its run returns. A new oneof arm, no layout change. A run that sends none
    is marked exited at its return, as before.
  - A cdylib's create entry can fail. `heph_plugin_create` returns bare
    `PluginComponents`, with no error slot; a create that fails, or panics,
    now returns a bundle that exports nothing and carries an encoded
    `CreateMeta { error }` (envelope.proto) in `PluginComponents.meta`. The
    host fails the plugin's load with it ("plugin "<name>" failed to create:
    …", exit 1, message capped and escaped, the diagnostic at the config
    stage) and keeps none of the components; `meta` bytes it cannot decode
    fail the load too. The SDK's `plugin_sdk::stabby::create_entry(cfg,
    build)` is the whole body of a create entry: it decodes the config, runs
    `build`, and turns an error or a caught panic ("panicked during create:
    …") into that bundle. Before, a create error was logged with an empty
    bundle returned (the workspace then failed far away, on "unknown
    driver") and a create panic was a non-unwinding abort. The create
    entry's layout is unchanged, so stabby's check passes on it. With the
    minimum raised, every plugin a host loads reports this way, so no host
    capability gates it.

  The outcomes and the supervisor's replies are layout changes stabby's
  check sees. A 0.21 plugin's error would decode as an empty chain, so
  `MIN_PLUGIN_ABI` rises to 0.22.0 and every plugin is rebuilt. A 0.21
  plugin is refused at load: "built against a different heph ABI (plugin
  0.21.x; host 0.22.0, which loads ^0.22.0)". With the minimum raised, every
  plugin the host loads reads `cancel_key` (0.19.1) and `log_capture`
  (0.21.1), so the host sends both without checking the plugin's ABI, and
  `plugin_abi::LOG_CAPTURE_SINCE` and `plugin_abi::CANCEL_KEY_SINCE` are
  removed from plugin-abi's public API: an out-of-tree crate that named
  them no longer compiles.
- **0.21.3** (additive patch) — host paths.
  `RunResponse.host_paths` and `ManagedRunResponse.host_paths` (2, `repeated
  string`) list host paths whose nix closures cover what a run's outputs name;
  the host validates them on decode (absolute, normalized, UTF-8, at most 64),
  stores them with the cache entry, and reruns a local hit whose path is gone.
  Both skews degrade to 0.21.2's behaviour: an older plugin declares nothing,
  a newer plugin's list is dropped by an older host. No plugin must be rebuilt.
- **0.21.0** (break) — outputs from failed targets. `CODEGEN_MODE_IN_PLACE`
  (3) changes meaning: it now also asks the host to write back what a run that
  exited with a code from 1 to 127 left behind (`InPlace { write_on_failure:
  true }`), and the appended `CODEGEN_MODE_IN_PLACE_ON_SUCCESS` (4) is what 3
  meant before. `TargetDef.failure_outputs` (14, `FailureOutput`s of
  `PathContent`) declares what a failed run keeps for its diagnosis, never an
  output and never hashed. `RunFailure.write_back` (5, `OutputArtifactRef`s)
  carries a failed `in_place` run's fixes as the host's `FailureWriteBack`
  context, beside and never inside its `artifacts`, decoded as leniently. Both
  new fields decode empty when absent, and an unknown codegen value stays a
  decode error, never read as a tree write. A 0.20 plugin's `IN_PLACE` never
  asked for a write-back on failure, so `MIN_PLUGIN_ABI` rises to 0.21.0:
  every plugin must be rebuilt. It is a Rust source break as well:
  `CodegenMode::InPlace` became the struct variant `InPlace { write_on_failure }`
  and `CodegenMode` no longer derives `SpecEnum`, so a plugin that matched
  `InPlace` or parsed the mode through `SpecEnum` must change its code, not
  just rebuild.

  A timed-out run says so across the seam. `StableCancel` gains
  `cancel_timed_out(cancel_key)`, appended after `cancel`: the host sends it
  instead of `cancel` for a run its `timeout` stopped, and the plugin cancels
  that run's token as timed out, so the driver's `Cancellable::timed_out` reads
  what the host's token does (a request cancel stays `cancel`). An id that is
  not a cancel key is a plain cancel. This is a vtable change, which the
  0.21.0 rebuild already covers; no wire message changes. `Cancellable` gains
  the required `timed_out()` method, a Rust source break for a plugin that
  implements `Cancellable` itself.
- **0.20.0** (break) — `ParamType.literal` (6, `string`), a member of the
  `kind` oneof: exactly one string (`ParamType::Literal`). A closed set is a
  `union` of literals, so a cdylib driver's `workdir`-style field reaches the
  LSP as `"a" | "b"` rather than `string`; a oneof member has presence, so
  `literal = ""` is a literal, not a missing kind. Types travel plugin → host
  only (driver and provider-state schemas, function signatures). An old plugin
  never sends a literal, but a 0.19 host would see a new plugin's literal as
  no `kind` at all and refuse the schema (`missing field ParamType.kind`), so
  the change is not additive: a patch would let a 0.19 host load the plugin
  and fail it per schema. `MIN_PLUGIN_ABI` rises to 0.20.0: every plugin must
  be rebuilt.
- **0.19.1** (additive patch) — target timeouts. `TargetDef.timeout_ms` (13,
  `uint64`): how long the run may take, which the host enforces around the
  driver's `run`. Absent is no limit; a present 0 is refused at decode. Never
  hashed. A timeout cancels one run, but a cancel across the seam named the
  whole request (`StableCancel::cancel(request_id)`, shared by every target of
  the request: it tripped every in-flight call of that driver and parked the id
  for the next one), so `ManagedRunRequest.cancel_key` (16, `string`) gives each
  run call a key of its own. The host mints it (unique in the process, starting
  with `plugin_abi::CANCEL_KEY_PREFIX`) and cancels the run by it alone; the SDK
  registers the run's token under it before the `run` dispatch returns, so a
  cancel is never early and a key is never parked — one naming no run in flight
  is for a run that ended, and is dropped. A request cancel still reaches every
  run: each run's token is cancelled with its request. `request_id` is still
  sent and still keys the runner callback. The skew, both ways: a 0.19.0 plugin
  is sent no key (the host reads its reported version) and is cancelled by
  `request_id` as before; it cannot declare a timeout (its `TargetDef` has no
  such field), so its runs are cancelled only with their request, where the
  request-wide cancel is right. A 0.19.1 plugin on a 0.19.0 host gets no key and
  falls back to `request_id`, and its `timeout_ms` is dropped at decode, so its
  targets run unbounded: accepted, by decision — no host capability bit refuses
  it. `TargetDef` struct literals in SDK code need the new field (a source
  break, not a wire break). `MIN_PLUGIN_ABI` stays 0.19.0.
- **0.19.0** (break) — the exec-runner seam says whether the target runs on a
  terminal. `PrepareRequest` and `RunnerRequest` (`hexecrunner::wire`) end in
  a `tty` byte, read into `RunnerCtx::tty`, so a runner that moves the target
  behind another transport can hand a terminal through: the oci runner enters
  a `--shell` with `docker exec -it`. The frames are hand-encoded bytes, not
  prost, so there is no absent-field default. A 0.18 plugin's runner would
  ignore this host's trailing byte and never see the flag (the terminal silently
  missing, the bug this fixes), and a 0.18 plugin driver's frame is truncated
  to this host. `MIN_PLUGIN_ABI` rises to 0.19.0: every plugin must be
  rebuilt.
- **0.18.0** (break) — a run's terminal failure is one `RunFailure` in
  `RunOutFrame`'s oneof (7): the message, the exit status and the failure's
  `artifacts` (4, `OutputArtifactRef`s — normally the run's `log.txt`). It
  replaces `string error` (4) and the out-of-oneof `ExitStatus exit` (5), both
  now reserved. Any failure may carry artifacts, with or without an exit. The
  host rebuilds them as the same `FailureArtifacts` context the plugin
  attached, so a cdylib driver's failure box shows the log tail as an
  in-process driver's does; an artifact that does not decode is dropped and the
  message and exit are kept. A 0.17 peer would see no terminal frame
  on a failure, so `MIN_PLUGIN_ABI` rises to 0.18.0: every plugin must be
  rebuilt.
- **0.17.4** (additive patch) — target resources. `TargetDef.resources` (12,
  `map<string, string>`): the pools a def reserves, each amount as written in
  its pool's unit (only declared pools present, empty means one cpu; a
  driver advertising its targets' cost, e.g. `cpu: "0.1"`, sends it here as
  an ordinary entry). `ManagedRunRequest.allotment` (15, `map<string, string>`): each pool the host
  granted, rendered by its unit, which `${resource:<pool>}` substitutes; absent
  means "told nothing". A 0.17.3 plugin's defs reserve one cpu and it ignores the
  allotment; a 0.17.4 plugin on a 0.17.3 host loses its `resources` at decode and
  is told nothing. Neither field is hashed. `TargetDef` struct literals in SDK
  code need the new field (a source break, not a wire break). `MIN_PLUGIN_ABI`
  stays 0.17.0.
- **0.17.3** (additive patch) — `EntrypointWorkdir.TREE_PACKAGE` (4): an
  entrypoint run in its package's dir in the real tree. `ROOT` (2) is renamed
  `TREE_ROOT`, same number, so the wire is unchanged. A def carrying the new
  value sent to an older host is refused at decode (`Entrypoint.workdir` must be
  one the build knows), never run elsewhere. `MIN_PLUGIN_ABI` stays 0.17.0.
- **0.17.2** (additive patch) — a run on the host's PTY. `RUN_STDIO_PTY` (3),
  `RunOptions.pty_slave_fd` (8, a descriptor whose ownership moves with the
  message, so it is decoded once and only by a transport sharing the host's
  process), `Entrypoint.offers_pty` (3), and the run frames `RunInFrame.cont` (5)
  and `RunOutFrame.stopped` (6). A driver offers a PTY by setting the bit, so an
  older plugin is never sent a slave and its run inherits, with a warning.
  `MIN_PLUGIN_ABI` stays 0.17.0; no plugin must be rebuilt.
- **0.17.1** (additive patch) — entrypoints. `TargetDef.entrypoint` (11),
  `ManagedRunRequest.options` (14, sent only for a def that declared an
  entrypoint), `RunInFrame.signal` (4, an OS-local signo), `RunOutFrame.exit`
  (5, outside the oneof so `error` stays the terminal frame) and
  `CreateConfig.host_capabilities` (5; absent = no capability). The run's request
  stream is now live: the host ends it only after reading the terminal frame,
  and a plugin never waits for its end before sending that frame — a plugin on
  a 0.17.0 host sees the end right after `start` and reads it as "no signals".
  `MIN_PLUGIN_ABI` stays 0.17.0; no plugin must be rebuilt.
- **0.17.0** — explicit presence, buffa codegen. The wire stays protobuf with
  the same messages, field numbers and types, but every proto is edition 2024
  with explicit presence on every singular field, generated by buffa instead of
  prost. A field the sender did not set is absent instead of its zero value,
  and the decoders tell the two apart: a field the receiver cannot do without
  (an addr's package and name, a spec's driver, a dep's or input's hash flags,
  a def's cache config and hash, a request id, a create config's root/home/name)
  fails the decode with `missing field Message.field`; the zero-value sentinels
  (an empty listed driver = unknown, an empty declared driver = the provider
  default, an empty hashout = none, `LEVEL_UNSPECIFIED`) are spelled as absence,
  and a present empty value there is malformed. A present-empty
  `ListedFacts.driver` is the one message a 0.16 peer could validly send that
  this host now rejects. The frozen create surface did not move, so
  `get_stabbied` alone would still accept a 0.16 plugin — whose prost encoder
  omits every zero, which this host reads as missing required fields, call by
  call. So 0.17.0 also starts the **load-time version check**: the new required
  `heph_plugin_abi_semver` entry (`ABI_SEMVER_SYMBOL`), and `MIN_PLUGIN_ABI` =
  0.17.0, accepting `^0.17.0`. A 0.16 plugin exports no version and is refused
  once, at load, as predating 0.17.0. Every plugin must be rebuilt, as for
  0.16.0. From here on: additive = patch, break = minor + raised
  `MIN_PLUGIN_ABI` (see "The convention" above).
- **0.16.0** — functions belong to plugins. `PluginComponents` lost
  `provider_name` (the manifest names the plugin) and gained `functions`
  (`NamedFunction`: name + `FunctionDef` metadata, decoded once at load; bad
  metadata fails the load) and `function_handle` (one `DynPluginFunctions` per
  plugin, dispatched by `pb::FunctionMethod`). `CreateFn` takes the engine's
  `DynFunctionRegistry` per instance. `StableProvider::invoke_registry` is gone;
  `ProviderMethod` 5, 6 and 8 are reserved. `CallRegisteredRequest.provider` is
  `plugin` (same number). `CreateConfig.name` (4) carries the manifest name.
