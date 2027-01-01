# Plugin functions

A BUILD file calls `heph.<plugin>.<fn>(…)`: `heph.fs.glob("*.go")`,
`heph.go.build_addr("./lib")`, `heph.gh.actions_id_token(…)`. Each one is
a **function of a plugin**. It is a component next to the plugin's provider,
drivers, hooks and runners, and not a method on a provider.

`<plugin>` is the plugin's name. For a builtin, that is its registration key. For
any other plugin, it is the `name` in the manifest, whether the functions are
native (a cdylib) or Starlark ([PLUGINS.md](PLUGINS.md)). A plugin can ship
functions and nothing else. The `auth` plugin has a driver and functions, and no
provider.

`heph inspect functions` lists every function as `<plugin>.<signature>`, sorted
by plugin, then function.

## Writing one

A native or builtin function implements `PluginFn` (`hplugin::function`, which the
SDK re-exports as `plugin_sdk::function`). You register it as a `PluginFnDef`: its
bare name, its `FnSignature`, a one-line doc for the LSP, and the handler. How you
add a function depends on the kind of plugin:

- **Builtin**: return it in `PluginParts.functions` from `register_plugin` /
  `register_plugin_factory`.
- **cdylib**: add it with `Plugin::new().function(def)` in the `build` function
  that the library exports, `plugin_sdk::export!(PluginDef::new(build))`.
  - If `build` returns an error or panics, the plugin does not load, and heph
    reports that error and exits 1. Never return an empty `Plugin` instead.
  - heph receives each function's metadata once, at load. If heph does not accept
    the metadata, the plugin does not load.
  - Every call runs on the plugin's own runtime, so a function may use tokio.
  - Publish the library as the `lib` asset of a manifest whose `functions` entry
    runs on `core.native`. `heph tool plugin pack` writes that manifest
    ([PLUGINS.md](PLUGINS.md#pack)).
- **Starlark**: write a public top-level `def` in the module that the manifest's
  `entries.functions` names. The `buildfile.starlark` host runs it. Its signature
  comes from its annotations, and its doc from its docstring. A call runs the def
  in the evaluator of the calling BUILD file. So what it declares goes directly
  into the caller's package, with no `FnOutcome`. See
  [Authoring a Starlark plugin](PLUGINS.md#authoring-a-starlark-plugin).

A whole number in a BUILD file reaches a function, a driver option or a
`provider_state` exactly, from -2⁶³ to 2⁶⁴-1. heph refuses a number outside that
range, and names its line and field. Write such a number as text. In Rust a whole
number is a `Value::Int` if it fits `i64`, else a `Value::Uint`, so handle both.
The type `int` accepts both. A number written as a float (`3.0`, `1e3`) stays a
float.

The engine enforces the signature on every call: arity, types, defaults and the
return value. A native or builtin function returns an `FnOutcome`. It holds the
value that replaces the call, and any targets and `provider_state` that the
function **declared**. The host merges these into the calling package, as if the
BUILD file had written them.

## A function is pure

The author of a function must follow this contract. Nothing checks it at runtime.

The outcome of a function is its value **and** what it declares. The outcome may
depend only on:

- its arguments, the calling package (`ctx.pkg`) and the workspace root
  (`ctx.root`);
- the plugin's identity, its YAML `options:`, and what the host gave it at
  construction (`root`, `skip_dirs`, `skip_globs`);
- the host OS and arch;
- the workspace tree under the root, as the plugin's walker sees it. This is only
  for a function whose docs say that it reads the tree (`heph.fs.glob`,
  `heph.fs.parent`).

A function must not read the environment, the cwd, `$HOME`, the clock, the
network, or a path outside the root. Its outputs must never contain an absolute
path. Values and declarations are relative to the workspace or to the package.

A Starlark plugin's functions cannot break most of these rules. They have no API
to read files, and no `heph.core.num_cpu` or `heph.core.resource`. They see their
own files only as `//@heph/plugin` addresses, never as paths
([PLUGINS.md](PLUGINS.md#what-is-refused)).

The contract has two reasons:

- A function's value goes into `TargetSpec.config`, and so into the def hash of
  every target that uses it.
- The host may use a whole outcome again instead of a second call (the buildfile
  provider's package cache). It does so only within one engine's lifetime, never
  across invocations.

### A bad example

```rust
// DON'T: reads the environment and the clock.
async fn call(&self, ctx: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
    let who = std::env::var("USER").unwrap_or_default();
    let now = std::time::SystemTime::now();
    Ok(Value::String(format!("//{}:gen_{who}_{now:?}", ctx.pkg)).into())
}
```

Every machine and every run computes a different address. So every consumer's def
hash differs per machine and per run, and the cache never hits. Within one engine,
the value is what the first call saw. If a target needs a user name or a
timestamp, it must read it at run time, as a declared input, and not at BUILD
evaluation.

The credential functions of a vendor plugin (`heph.aws.sso_profile`,
`heph.gcp.access_token`, `heph.k8s.exec_credential`) use
`hplugin::credential::declare`:

- `ExecSource` writes the dict that `heph.auth.exec(...)` returns.
- `pure_fn` wraps a body that reads only its arguments.
- `testing::assert_pure_across_environments` runs a unit test again in a child
  process, with a different environment, `$HOME` and cwd. It compares the two
  outcomes.

See docs/CREDENTIALS.md, "Vendor functions", and each plugin's page under
docs/plugins/.

## Calling another plugin's function

A plugin reaches another plugin's function through the engine's registry, by
`(plugin, fn)`, with a `FunctionCaller`:

- a builtin gets one in `PluginInit.functions` (a `FunctionSlot`);
- a cdylib gets one in the `CreateCx` that its `build` function is given.

Each `FunctionCaller` belongs to one engine. Never keep one in a process-global.
Otherwise a second engine in the same process calls the functions of the first.

A call through either one fails in two cases:

- The engine has not finished registering plugins. The engine seals the registry
  before any provider evaluates a source file, for example the buildfile
  provider's BUILD files.
- The engine is gone.

Pass on what the inner call declared with `FnOutcome::absorb`:

```rust
let mut out = FnOutcome::from(Value::Null());
let addr = out.absorb(functions.call("codegen", "rule", ctx, args).await?);
out.set_value(addr);
```

If you read `.value()` and drop the rest, you lose the declarations. A lost target
gives an error ("target not found"). A lost `provider_state` gives no error.

You cannot call a Starlark plugin's function this way, because it runs in a BUILD
file's evaluator. The call fails with `heph.<plugin>.<fn>: starlark function;
callable from BUILD files only`. Starlark plugins do not call each other.

heph stops functions that call each other without end:

- The limit is 64 calls deep: `heph.a.f: plugin functions call each other without end: stopped 64
  calls deep (… -> heph.a.f -> heph.b.g -> heph.a.f)`.
- If each call runs as a task of its own, as a cdylib's calls do, the limit is 256
  open calls for one package.
- A Starlark function that calls itself ends in Starlark's own
  `call stack overflow`.
- heph does not limit a native function that recurses inside its own code, not
  through a `FunctionCaller`. The plugin must limit it.

## When a name is wrong

A reference to a plugin or function that does not exist fails before heph
evaluates the BUILD file. The error has the file and line:

```
p/BUILD:2:57-70: heph.fss.glob: no plugin named "fss" (did you mean "fs"?); plugins with functions: auth, fs, go, http_fetch, relocate. A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in `.hephconfig`. See `heph inspect functions`
p/BUILD:1:8-19: heph.fs.glb: plugin "fs" has no function "glb"; available: base, dir, glob, join, parent. Did you mean "glob"?
```

heph refuses a native plugin that it cannot work with before it registers any of
the plugin's functions. It checks the manifest's `host.requires` first, before it
downloads any asset. The message names the side to upgrade:

```
plugin "go" 1.4.0 (manifest https://x/m.json) needs protocol 15 or newer; this heph speaks up to 14. Upgrade heph, or use an older release of "go".
plugin "go" 1.4.0 (manifest https://x/m.json) needs "runtime_read", which this heph does not have. Upgrade heph, or use an older release of "go".
plugin "go" 0.42.0 (manifest https://x/m.json) speaks up to protocol 3; this heph needs 4 or newer. Install a newer release of "go".
```

After the download, what the library reports decides. heph refuses a library that
does not match its manifest: "its manifest says protocol 1 to 12, its
library says 1 to 9. Use another release of "go", or report this to its author.
If you build it yourself, repack it."

A plugin that is older than the protocol has a version string in its manifest.
heph refuses it with "plugin … was built before heph's plugin protocol." and says
what to do. See [PLUGINS.md](PLUGINS.md).

heph refuses a Starlark plugin that needs a newer `buildfile.starlark` API level
in the same way, before the download. [PLUGINS.md](PLUGINS.md) explains how heph
loads plugins.
