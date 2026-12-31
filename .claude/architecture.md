# Architecture

**heph** is a build/task execution engine with a provider/driver plugin model.

## Core Concepts

- **`Addr`** (`crates/model/src/htaddr/`) — target address in `//package:name` format. The fundamental identifier for any target.
- **`Matcher`** (`crates/model/src/htmatcher/`) — a composable query predicate (by addr, label, package, prefix, or boolean combinations) used to select targets.
- **`Provider`** (`crates/plugin/src/provider.rs`) — a source of target definitions. Implements `list`, `list_packages`, `get`, and `probe`. The `pluginbuildfile` provider discovers packages by walking the filesystem for `BUILD` files and evaluates them as Starlark.
- **`Driver`** (`crates/plugin/src/driver.rs`) — executes targets. Given a `TargetSpec` from a provider, a driver `parse`s it into a `TargetDef` (with inputs/outputs/sandbox config), then `run`s it to produce `OutputArtifact`s.
- **`Engine`** (`crates/engine/src/engine/engine.rs`) — holds the provider and driver registries plus a local cache. Entry point for all queries and execution.
- **`RequestState`** (`crates/engine/src/engine/request_state.rs`) — per-request context: cancellation token, and `Memoizer` instances for deduplicating in-flight `result` and `execute` calls. Dropped automatically cleans up the request registry.
- **Plugins** — every provider, driver, function, hook and runner belongs to a named plugin (`PluginParts`, registered with `Engine::register_plugin` / `register_plugin_factory`, or a cdylib named by its manifest). A component with no local name is reachable as `<plugin>`, one with a local name as `<plugin>.<local>`. Plugin names match `[a-z_][a-z0-9_]*`, `core` is reserved, and names are unique across builtins and cdylibs.
- **Plugin hosts** (`docs/PLUGINS.md`, "Writing a host") — a plugin's manifest names the host that runs it: the engine's own `core.native` for a library, or one that another plugin provides, `<plugin>.<local>`. The author of a host implements `Adapter` (`crates/host-api`), which turns a guest's files into components; the builtin Starlark host implements the same trait. The engine loads each plugin once its hosts are there, whatever the order in `.hephconfig` (`crates/engine/src/engine/plugin_host.rs`), and ends the guests before the host. heph puts nothing of a host or of a guest's code into a key: a driver whose output depends on them has that in its def hash, on a host or not.
- **Plugin functions** (`PluginFn`, `crates/plugin/src/function.rs`, `docs/PLUGIN_FUNCTIONS.md`) — a plugin may expose functions surfaced in BUILD files as `heph.<plugin>.<fn>(…)`; they are the plugin's, not a provider's, so a plugin can ship functions with no provider. The engine builds one `FunctionRegistry` keyed `(plugin, fn)` while plugins register and seals it before the first BUILD evaluation; every plugin reaches it through a per-engine `FunctionSlot` (`PluginInit.functions`; a loaded plugin calls it through `CreateCx.functions`), which errors before the seal and holds the registry weakly. A function is pure (see `PluginFn`'s docs). A function returns an `FnOutcome`: the value substituted at the call site plus any `target()`/`provider_state()` it **declared**. Declaring functions are the "build-file plugin" primitive — a wrapper (e.g. a codegen rule around the `exec` driver) that stands up targets for its caller. The buildfile provider checks declarations exactly as it checks `target()` (including parsing `transitive` through the same code), sorts them by name so a function's iteration order never reaches a def hash, and merges them into the calling package. Declarations cross the plugin protocol (`proto/protocol/function.proto`), so a loaded plugin's function declares targets exactly as an in-process one does. One hop no guard can police: a function that calls **another** plugin's function (by `(plugin, fn)`, through its `FunctionCaller`) must `FnOutcome::absorb` the inner outcome, or declarations stop at that hop.
- **The engine knows no plugin** (U27). `engine`, `core`, `plugin` (the SDK and `htspec`) and the host renderers (CLI, TUI, `plugin-gh`) handle what providers and drivers report, and know nothing about any particular plugin: no BUILD/`.bzl`/Starlark in their logic, identifiers, user-facing text or doc comments, beyond a marked example ("e.g. the buildfile provider's `d/BUILD`"). A culprit file is "a source file a provider reported", and messages quote the path it reported; wording that needs a plugin's vocabulary comes from the plugin. Anything the engine needs to know about a plugin's sources (which file failed, which packages it reached) is reported by the provider (`FileEvalFailed`), never inferred from file names, extensions or error text. `tests/root/plugin_agnostic_gate.rs` fails on plugin names in the code and string literals of `engine`, `core` and `plugin`; comments and test code may use them.

## Execution Flow

```
Engine::result(addr)
  → Engine::get_spec(addr)    # asks each Provider::get() in order
  → Engine::get_def(addr)     # Driver::parse(TargetSpec) → TargetDef
  → Engine::execute()         # Driver::run(TargetDef) → OutputArtifacts
  → Engine::cache_locally()   # writes to <home>/cache/ (.heph/cache/ by default) if target.cache == true
```

Input hash is computed before `execute()`. Cache hit skips `Driver::run` entirely.

## Target Model

Targets are **isolated** and **side-effect-free**:

- **Isolation** — each target runs inside a sandbox. It sees only its declared inputs; no ambient filesystem access, no implicit dependencies.
- **No side effects** — targets must not write outside their declared output paths.
- **Automatic hashing** — content hash of all declared inputs computed before execution. Hash match = cache hit, skip execution.
- **Reproducibility** — same inputs must always produce same outputs. No timestamps, random seeds, or host-specific paths in outputs, and a target's outputs must not depend on its allotment (what `${resource:<pool>}` is substituted with; see `docs/RESOURCES.md`).

When implementing a new `Driver`:
1. Declare every file, env var, and tool version the target reads as an input.
2. Declare every file the target writes as an output.
3. Do not read or write anything outside those declarations.

## Proto / Codegen

`proto/protocol/` is the plugin protocol, heph's only protobuf schema. The `gen` devenv command (`tools/protogen`) writes its Rust code into `crates/plugin-abi`, in no commit. Outside that crate use the newest shapes, `plugin_abi::protocol::pb`. How to add to it: `docs/PLUGIN_PROTOCOL.md`.

## Workspace Layout

- `crates/engine/src/engine/` — core engine, query, result, caching
- `crates/plugin/src/` — provider/driver traits
- `crates/plugin-buildfile/src/pluginbuildfile/` — filesystem `Provider` that reads Starlark `BUILD` files
- `crates/plugin-exec/src/pluginexec/` — `Driver` that executes targets as subprocesses
- `crates/model/src/htaddr/`, `crates/model/src/htmatcher/` — address and matcher parsing
- `crates/core/src/hasync/` — cancellation token abstraction over `tokio`
- `crates/core/src/hmemoizer/` — async memoizer for deduplicating concurrent requests
- `src/commands/` — CLI subcommands (`run`, `query`, `inspect`, `tool`)
- `proto/protocol/` — the plugin protocol's `.proto` files
- `crates/plugin-abi`, `crates/plugin-link-*` — the protocol, its C layer and the links that carry it
- `crates/plugin-runtime`, `crates/plugin-sdk` — heph's end of it and the plugin's