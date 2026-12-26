# pluginexec Sandbox

This document describes how the pluginexec driver constructs and isolates the process environment for target execution.

## Environment Isolation

**The parent process environment is fully cleared** (`env_clear()`). No host variables leak into the sandbox. Only variables explicitly declared in the target spec or injected by the engine are available.

## Environment Variables

### User-declared variables

Three mechanisms exist for injecting environment variables, differing in when they are resolved and whether they affect the cache hash:

| Field             | Resolved at  | Affects hash | Description                                    |
|-------------------|-------------|--------------|------------------------------------------------|
| `pass_env`        | parse time   | yes          | Capture named vars from host at parse time     |
| `runtime_pass_env`| execute time | no           | Pass named vars from host at execution time    |
| `runtime_env`     | execute time | no           | Inject literal key=value pairs at runtime      |

- `pass_env` and `runtime_pass_env`: if the named variable is absent from the host, it is silently skipped (not an error).
- Only `run`, `deps`, and `pass_env` contribute to the target's cache hash. `runtime_pass_env` and `runtime_env` are excluded intentionally so they can carry dynamic values without invalidating cached outputs.

### Auto-injected output variables

For each declared output group:

| Variable      | Value                                                      |
|---------------|------------------------------------------------------------|
| `OUT`         | Space-separated paths for the default (unnamed) group      |
| `OUT_<GROUP>` | Space-separated paths for the named group (uppercased)     |

Glob-pattern outputs do not populate these variables (paths are unknown before execution).

### Auto-injected input/dependency variables

For each dependency group after inputs are unpacked:

| Variable          | Value                                                              |
|-------------------|--------------------------------------------------------------------|
| `SRC`             | Space-separated unpacked file paths for the default group          |
| `SRC_<GROUP>`     | Space-separated unpacked file paths for the named group (uppercased)|
| `LIST_SRC`        | Absolute path to a `.list` file containing one path per line (default group) |
| `LIST_SRC_<GROUP>`| Absolute path to a `.list` file for the named group                |

The `.list` files are written to the sandbox root as `dep_<group>.list` before the process starts. They are useful when the number of inputs would overflow command-line limits.

Both list a group's files **sorted by path**, byte by byte, the same on every platform: `deps`, `runtime_deps` of the same group and any `transitive` deps a producer adds to it, together. The order a target or a group lists its deps in never reaches the run, and reordering a list keeps the target cached. A command that needs an order (`cat a b`, a link line) names its deps, `deps = {"first": …, "second": …}`, and reads `$SRC_FIRST $SRC_SECOND`. `dep_list_is_sorted_by_path` pins it.

`SRC_<GROUP>` grows with the group. Past the per-variable limit (128 KiB on Linux) it is dropped before the spawn, so a large group is read through `LIST_SRC_<GROUP>`.

### Auto-injected scratch-cache variables

For each address in the target's `scratch` attribute:

| Variable            | Value                                                            |
|---------------------|------------------------------------------------------------------|
| `SCRATCH_<NAME>`    | Absolute path to the resolved scratch directory, where `<NAME>` is the declaration's target name uppercased with non-alphanumerics as `_` |
| *(declared `env`)*  | The same path, under the name the declaration chose — e.g. `env = "GOCACHE"` |

A `scratch` declaration names its own variable with `env`; without one the
`SCRATCH_<NAME>` form applies. The path is absolute and stable across runs for a
given cache, so a tool may record it.

Unlike every other variable here, a scratch directory is **writable, carried
between runs, and not hashed**. It is a cache and nothing more: the target's
outputs must be identical whether it is warm, cold, or absent, which is what
`heph --scratch=off` audits. Never write anything there that the target's outputs
depend on.

A scratch collides loudly rather than silently: a declaration whose variable name
is already set by the target's own `env`, or two declarations claiming one name,
is an error at execution time, not a silent overwrite.

## Working Directory and Filesystem Layout

```
<engine_home>/sandbox/<package>/<target>/
├── ws/
│   └── <package>/          ← process current_dir (cwd)
├── dep_<group>.list         ← one per dep group (SRC list files)
└── log.txt                  ← merged stdout + stderr
```

- The process runs with `cwd = ws/<package>`.
- All declared output paths are relative to this directory.
- Input artifacts are unpacked into `ws/` before the process starts.
- There is no OS-level filesystem isolation (no chroot or container). The sandbox is a logical boundary enforced by path scoping.

## Driver Modes

### `exec`
Commands are executed directly. `run` must be a list of the executable and its arguments.

### `bash`
Commands are joined with newlines and passed to `bash` with:
- `--noprofile --norc` — skip bash startup files
- `-u` — error on undefined variables
- `-e` — exit on first error
- `-o pipefail` — pipeline fails if any stage fails

There is deliberately no POSIX `sh` mode. `pipefail` is not in POSIX.1-2017 and
implementations disagree — macOS `/bin/sh` (bash in POSIX mode) accepts it,
Linux `/bin/sh` (dash) rejects it — so an `sh` mode would report only a
pipeline's *last* stage status. A failing producer would then be a silent
success, and the engine would cache a revision for a build that failed.

## Process Lifecycle

- `kill_on_drop(true)`: process is terminated if the driver is dropped.
- Cancellation: if the cancellation token fires, the child is killed and the run returns `Err("cancelled")`.
- Stdin: piped from the request if provided, otherwise `/dev/null`.
- Stdout/stderr: teed to both `log.txt` and the optional caller sink simultaneously.
- Non-zero exit code: run fails; `log.txt` content is included in the error message.

## Target Spec Reference

```starlark
exec(
    run = ["executable", "arg1"],   # or bash(run = ["shell command"])

    deps = {
        ""       : ["//pkg:target"],        # default group → SRC
        "tools"  : ["//tools:compiler"],    # named group   → SRC_TOOLS
    },

    out = {
        ""      : ["output.bin"],           # default group → OUT
        "dist"  : ["dist/"],                # named group   → OUT_DIST (trailing / = dir)
        "objs"  : ["*.o"],                  # glob (no OUT_ variable set)
    },

    cache = True,                   # default; False disables local + remote caching

    pass_env         = ["CC", "CXX"],               # captured at parse time, hashed
    runtime_pass_env = ["HOME", "USER"],             # captured at run time, not hashed
    runtime_env      = {"BUILD_MODE": "release"},    # literal, not hashed
)
```

Output path rules:
- Trailing `/` → collected as a directory tree (`DirPath`)
- Contains `*`, `?`, or `[` → treated as a glob (`Glob`)
- Otherwise → single file (`FilePath`)
