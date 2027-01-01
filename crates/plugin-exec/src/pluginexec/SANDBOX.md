# pluginexec Sandbox

This document describes how the pluginexec driver builds and isolates the environment of the process that runs a target.

## Environment Isolation

**The driver fully clears the environment of the parent process** (`env_clear()`). No host variable reaches the sandbox by itself. The process has only the variables that the target spec declares or that heph sets.

## Environment Variables

### User-declared variables

These fields set environment variables. They differ in when heph reads the value, and in whether the value affects the cache hash:

| Field             | Resolved at  | Affects hash | Description                                    |
|-------------------|-------------|--------------|------------------------------------------------|
| `env`             | execute time | yes          | Set declared key=value pairs                   |
| `pass_env`        | parse time   | yes          | Capture named vars from host at parse time     |
| `runtime_pass_env`| execute time | no           | Pass named vars from host at execution time    |
| `runtime_env`     | execute time | no           | Set declared key=value pairs, outside the hash |

- `pass_env` and `runtime_pass_env`: if the host does not have the named variable, heph skips it. This is not an error, and heph prints nothing.
- `runtime_pass_env` and `runtime_env` are not in the target's cache hash on purpose. They can hold values that change, and the cached outputs stay valid. `run`, `deps`, `tools`, `out`, `support_files`, `env` and `pass_env` are in the hash.

### Auto-injected output variables

For each declared output group:

| Variable      | Value                                                      |
|---------------|------------------------------------------------------------|
| `OUT`         | Space-separated paths for the default (unnamed) group      |
| `OUT_<GROUP>` | Space-separated paths for the named group (uppercased)     |

Outputs that are glob patterns are not in these variables, because their paths are unknown before execution.

The paths are relative to the package's directory, where the command starts. In `//a`, `out = "../shared/x"` gives `../shared/x`.

**Upgrading:** for an output outside the package, an older heph gave the path from the workspace's root. If a command corrects that with `$WORKSPACE_ROOT/$OUT`, `cd $WORKSPACE_ROOT` or `../$OUT`, use plain `$OUT` instead. If you keep the correction, a target with a file output fails, and one with a directory output can succeed and be empty. A path written out, such as `$WORKSPACE_ROOT/shared/x`, works with both versions.

### Auto-injected input/dependency variables

For each dependency group, after the inputs are unpacked:

| Variable          | Value                                                              |
|-------------------|--------------------------------------------------------------------|
| `SRC`             | Space-separated unpacked file paths for the default group          |
| `SRC_<GROUP>`     | Space-separated unpacked file paths for the named group (uppercased)|
| `LIST_SRC`        | Absolute path to a `.list` file containing one path per line (default group) |
| `LIST_SRC_<GROUP>`| Absolute path to a `.list` file for the named group                |

heph writes the `.list` files as `list/dep_<group>.list` in the sandbox directory before the process starts. Use them when there are too many inputs for a command line.

`SRC_<GROUP>` and the `.list` file both hold the group's files **sorted by path**, byte by byte, the same on every platform. The group's `deps`, its `runtime_deps` and any `transitive` deps that a producer adds to it are sorted together.

The run never sees the order in which a target or a group lists its deps, and a target stays cached when you reorder a list. A command that needs an order (`cat a b`, a link line) names its deps, `deps = {"first": …, "second": …}`, and reads `$SRC_FIRST $SRC_SECOND`. The test `dep_list_is_sorted_by_path` checks the sorting.

`SRC_<GROUP>` grows with the group. If it is larger than 128 KiB, heph drops it before it starts the process. That is the limit of Linux for one variable, and heph applies it on every platform. Read a large group through `LIST_SRC_<GROUP>`.

### Auto-injected scratch-cache variables

For each address in the target's `scratch` attribute:

| Variable            | Value                                                            |
|---------------------|------------------------------------------------------------------|
| `SCRATCH_<NAME>`    | Absolute path to the resolved scratch directory, where `<NAME>` is the declaration's target name uppercased with non-alphanumerics as `_` |
| *(declared `env`)*  | The same path, under the name that the declaration chose, for example `env = "GOCACHE"` |

A `scratch` declaration names its own variable with `env`. Without `env`, the
variable is `SCRATCH_<NAME>`. The path is absolute, and it stays the same across runs
for a given cache, so a tool may record it.

A scratch directory differs from everything else here: it is **writable, kept
between runs, and not hashed**. It is only a cache. The target's outputs must be
identical whether the cache is warm, cold, or absent. `heph --no-scratch` checks
this. Never write anything there that the target's outputs depend on.

Two values for one variable name are an error at execution time, never a silent
overwrite. This happens when the target's own `env` already sets the variable name of a
declaration, or when two declarations use the same name.

## Working Directory and Filesystem Layout

```
<engine_home>/sandbox/<package>/__target_<name>/   ← __target_<name>_<hash> if the address has args
├── ws/
│   └── <package>/          ← process current_dir (cwd)
├── list/
│   └── dep_<group>.list    ← one per dep group (SRC list files)
└── log.txt                 ← merged stdout + stderr
```

- The process runs with `cwd = ws/<package>`.
- All declared output paths are relative to this directory.
- heph unpacks input artifacts into `ws/` before the process starts.
- The operating system does not isolate the filesystem (no chroot or container). The sandbox is a logical boundary that depends on the paths heph gives to the process.

## Driver Modes

### `exec`
heph executes the command directly. `run` must be a list of the executable and its arguments.

### `bash`
heph joins the commands with newlines and passes them to `bash` with:
- `--noprofile --norc`: skip the bash startup files
- `-u`: an undefined variable is an error
- `-e`: exit on the first error
- `-o pipefail`: a pipeline fails if any stage fails

There is no POSIX `sh` mode, on purpose. `pipefail` is not in POSIX.1-2017, and
implementations differ. `/bin/sh` on macOS (bash in POSIX mode) accepts it, and
`/bin/sh` on Linux (dash) rejects it. An `sh` mode would therefore report only the
status of the *last* stage of a pipeline. If an earlier stage failed, the run would
look like a success, and the engine would cache a revision for a build that failed.

## Process Lifecycle

- `kill_on_drop(true)`: the process is killed if the driver is dropped.
- Cancellation: when the cancellation token fires, the child gets SIGINT, and SIGKILL after a grace period. The run returns `Err("cancelled")`.
- Stdin: piped from the request if it provides one, otherwise `/dev/null`.
- Stdout/stderr: written at the same time to `log.txt` and to the caller's sink, if there is one.
- Non-zero exit code: the run fails, and `log.txt` is attached to the error. The error message shows the last lines of it.

## Target Spec Reference

```starlark
target(
    name   = "example",
    driver = "exec",                # or "bash", with run = ["shell command"]
    run    = ["executable", "arg1"],

    deps = {
        ""       : ["//pkg:target"],        # default group → SRC
        "tools"  : ["//tools:compiler"],    # named group   → SRC_TOOLS
    },

    out = {
        ""      : ["output.bin"],           # default group → OUT
        "dist"  : ["dist/"],                # named group   → OUT_DIST (trailing / = dir)
        "objs"  : ["*.o"],                  # glob (its paths are not in OUT_OBJS)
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
