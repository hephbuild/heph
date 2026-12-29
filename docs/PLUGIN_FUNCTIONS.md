# Plugin functions

A BUILD file calls `heph.<plugin>.<fn>(…)`: `heph.fs.glob("*.go")`,
`heph.go.build_addr("./lib")`, `heph.gh.actions_id_token(…)`. Each one is
a **function of a plugin** — a component next to the plugin's provider, drivers,
hooks and runners, not a method on a provider. `<plugin>` is the plugin's name: a
builtin's registration key, or the `name` in a plugin's manifest, whether its
functions are native (a cdylib) or Starlark ([PLUGINS.md](PLUGINS.md)). A plugin
can ship functions and nothing else; the `auth` plugin is a driver plus
functions, with no provider.

`heph inspect functions` lists every function as `<plugin>.<signature>`, sorted
by plugin, then function.

## Writing one

A function implements `PluginFn` (`hplugin::function`, re-exported by the SDK as
`plugin_sdk::function`) and is registered as a `PluginFnDef` — its bare name, its
`FnSignature`, a one-line doc for the LSP, and the handler:

- **Builtin**: return it in `PluginParts.functions` from `register_plugin` /
  `register_plugin_factory`.
- **cdylib**: add it with `Plugin::new().function(def)` in the `build` function
  that the library exports, `plugin_sdk::export!(PluginDef::new(build))`. An
  error `build` returns, or a panic in it, fails the plugin's load with that
  error, exit 1 (never return an empty `Plugin` instead). Each function's
  metadata crosses once, at load; metadata heph does not take fails the
  plugin's load. Every call runs on the plugin's own runtime, so a function may use tokio.
  The library is published as the `lib` asset of a manifest whose `functions`
  entry runs on `core.native`; `tools/pluginmanifest` writes it
  ([PLUGINS.md](PLUGINS.md#native-plugin-releases)).
- **Starlark**: a public top-level `def` in the module the manifest's
  `entries.functions` names, run by the `buildfile.starlark` host. Its
  signature comes from its annotations and its doc from its docstring; a call
  runs the def in the calling BUILD file's evaluator, so what it declares lands
  in the caller's package directly, with no `FnOutcome`. See
  [Authoring a Starlark plugin](PLUGINS.md#authoring-a-starlark-plugin).

A whole number in a BUILD file reaches a function, a driver option or a
`provider_state` exactly, from -2⁶³ to 2⁶⁴-1. A larger one is refused with its
line and field: write it as text. In Rust it is a `Value::Int` if it fits
`i64`, else a `Value::Uint`, so handle both; the type `int` accepts both. A
number written as a float (`3.0`, `1e3`) stays a float.

The engine enforces the signature on every call (arity, types, defaults, the
return value). A native or builtin function returns an `FnOutcome`: the value substituted at the
call site, plus any targets and `provider_state` it **declared**, which the host
merges into the calling package as if the BUILD file had written them.

## A function is pure

This is the author's contract. Nothing checks it at runtime.

A function's outcome — the value **and** what it declares — depends only on:

- its arguments, the calling package (`ctx.pkg`) and the workspace root
  (`ctx.root`);
- the plugin's identity, its YAML `options:`, and what the host handed it at
  construction (`root`, `skip_dirs`, `skip_globs`);
- the host OS and arch;
- for a function documented as tree-reading (`heph.fs.glob`, `heph.fs.parent`),
  the workspace tree under the root, as the plugin's walker sees it.

It must not read the environment, the cwd, `$HOME`, the clock, the network, or a
path outside the root. Its outputs never contain an absolute path: values and
declarations are workspace- or package-relative.

A Starlark plugin's functions get most of this by construction: they have no
file-read API, no `heph.core.num_cpu` or `heph.core.resource`, and see their
own files only as `//@heph/plugin` addresses, never as paths
([PLUGINS.md](PLUGINS.md#what-is-refused)).

Why: a function's value lands in `TargetSpec.config`, and so in the def hash of
every target that uses it. The host may replay a whole outcome instead of calling
again, within one engine's lifetime (the buildfile provider's package cache) —
never across invocations.

### A bad example

```rust
// DON'T: reads the environment and the clock.
async fn call(&self, ctx: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
    let who = std::env::var("USER").unwrap_or_default();
    let now = std::time::SystemTime::now();
    Ok(Value::String(format!("//{}:gen_{who}_{now:?}", ctx.pkg)).into())
}
```

Every machine, and every run, computes a different address, so every consumer's
def hash differs per machine and per run: the cache never hits, and within one
engine the value is whatever the first call saw. If a target needs a user name
or a timestamp, it reads it at run time, as a declared input — not at BUILD
evaluation.

A vendor plugin's credential functions (`heph.aws.sso_profile`,
`heph.gcp.access_token`, `heph.k8s.exec_credential`) are built with
`hplugin::credential::declare`: `ExecSource` writes the dict
`heph.auth.exec(...)` returns, `pure_fn` wraps a body that reads only its
arguments, and `testing::assert_pure_across_environments` re-runs a unit test
in a child with the environment, `$HOME` and the cwd changed, and compares the
two outcomes. See docs/CREDENTIALS.md, "Vendor functions", and each plugin's
page under docs/plugins/.

## Calling another plugin's function

A plugin reaches another plugin's function through the engine's registry, by
`(plugin, fn)`, with a `FunctionCaller`:

- a builtin gets one in `PluginInit.functions` (a `FunctionSlot`);
- a cdylib gets one in the `CreateCx` that its `build` function is given.

Both are per engine — never stash one in a process-global, or a second engine in
the same process calls into the first one's functions. Both error when called
before the engine has finished registering plugins (the registry is sealed
before any provider evaluates a source file, the buildfile provider's BUILD
files for example), and after the engine is gone.

Relay what the inner call declared with `FnOutcome::absorb`:

```rust
let mut out = FnOutcome::from(Value::Null());
let addr = out.absorb(functions.call("codegen", "rule", ctx, args).await?);
out.set_value(addr);
```

Reading `.value()` and dropping the rest loses the declarations: a lost target
fails loudly ("target not found"), a lost `provider_state` silently.

A Starlark plugin's function cannot be called this way (it runs in a BUILD
file's evaluator): the call fails with `heph.<plugin>.<fn>: starlark function;
callable from BUILD files only`. Starlark plugins do not call each other.

Functions that call each other without end are stopped 64 calls deep, or, when
each call runs as a task of its own (a cdylib's do), at 256 calls open for one
package: `heph.a.f: plugin functions call each other without end: stopped 64
calls deep (… -> heph.a.f -> heph.b.g -> heph.a.f)`. A Starlark function that
calls itself ends in Starlark's own `call stack overflow`. A native function
that recurses inside its own code, not through a `FunctionCaller`, is the
plugin's to bound.

## When a name is wrong

A reference to a plugin or function that does not exist fails before the BUILD
file is evaluated, with its file and line:

```
p/BUILD:2:57-70: heph.fss.glob: no plugin named "fss" (did you mean "fs"?); plugins with functions: auth, fs, go, relocate. A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in `.hephconfig`. See `heph inspect functions`
p/BUILD:1:8-19: heph.fs.glb: plugin "fs" has no function "glb"; available: base, dir, glob, join, parent. Did you mean "glob"?
```

A native plugin that this heph cannot work with is refused before any of its
functions is registered. Its manifest's `host.requires` is checked first,
before anything is downloaded, and the message names the side to upgrade:

```
plugin "go" 1.4.0 (manifest https://x/m.json) needs protocol 15 or newer; this heph speaks up to 14. Upgrade heph, or use an older release of "go".
plugin "go" 1.4.0 (manifest https://x/m.json) needs "runtime_read", which this heph does not have. Upgrade heph, or use an older release of "go".
plugin "go" 0.42.0 (manifest https://x/m.json) speaks up to protocol 3; this heph needs 4 or newer. Install a newer release of "go".
```

The library itself has the final say once it is there. One that says something
else than its manifest is refused: "its manifest says protocol 1 to 12, its
library says 1 to 9. Use another release of "go", or report this to its author.
If you build it yourself, repack it."

A plugin from before the protocol has a version string in its manifest. It is
refused with "plugin … was built before heph's plugin protocol." and what to do:
see [PLUGINS.md](PLUGINS.md).

A Starlark plugin that needs a newer `buildfile.starlark` API level is refused
the same way, before download. How plugins are loaded is in
[PLUGINS.md](PLUGINS.md).
