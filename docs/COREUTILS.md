# Builtin coreutils

heph ships 64 POSIX utilities inside its own binary and can put them on the `PATH`
of every target. A recipe that runs `cp`, `install` or `sha256sum` then behaves the
same on Linux and macOS.

```
target      run = ["install -D $SRC $OUT"]
   ↓        resolved on the sandbox PATH
shim        <home>/coreutils/<version>/bin/install   ← a symlink to the heph binary
   ↓        exec, argv[0] == "install"
heph        dispatch at the top of main(), before clap
   ↓
applet      uu_install::uumain
```

## Why

The sandbox isolates *files*. It does not change what `cp` means on each host. Linux
has GNU coreutils and macOS has BSD tools, and common commands in recipes differ
between them:

| | |
|---|---|
| `install -D` | GNU-only. BSD `install` has no `-D`, so the recipe fails on macOS. |
| `sed -i` | GNU takes an optional suffix and BSD requires one. On macOS, `sed -i 's/a/b/' f` takes the script as the suffix, and `f` as the script. |
| `wc -l < f` | BSD pads the count with spaces, so a comparison with `"3"` passes on Linux and fails on macOS. |
| `sort` | The order comes from the locale, so the same input can have a different order on two machines. |

The last one is why heph itself has these tools, and not only a style guide. It
changes build *outputs*, not only exit codes, and nothing reports it. The contract of
a build system is "same inputs, same outputs". The tools that produce those outputs
therefore cannot be undeclared and different on each host.

## Using it

**On by default.** You configure nothing: the toolbox is already on the `PATH` of
every recipe. If users had to turn it on, most recipes would still differ between
hosts.

A workspace that needs the host's tools can turn the toolbox off, per driver:

```yaml
plugins:
  - builtin: exec
    options:
      coreutils: false
  - builtin: bash
    options:
      coreutils: false
```

The option also changes the def hash. If you turn the toolbox off, the targets that it
affects are invalidated. This is correct, because their outputs may change.

- `heph tool coreutils list` prints the set.
- `heph tool coreutils which cp` says whether heph ships that name, and what the host
  has instead. The `PATH` of a target chooses between these two.
- `heph tool coreutils run cp -r a b` runs one directly, to check what a flag does.

`list --json` prints `{version, upstream, applets}`, where `version` is
`COREUTILS_VERSION`. `which --json` prints `{name, builtin, host}`, where `host` is
null when the host has none. Both take `--fields` and `--jq` (`docs/JSON_OUTPUT.md`).
`run` has no JSON form: its output is the output of the applet, and every argument
after the name of the applet goes to the applet.

## What a target's PATH looks like

`hexecrunner` composes it (see `EXEC_RUNNERS.md`), and the driver only gives it a
`PathPolicy`. The builtins go in the **suffix**: last, after everything that the
environment provides:

```text
PATH = the target's tools  ++  what the target declared  ++  the runner's PATH  ++  heph coreutils
```

`EXEC_RUNNERS.md`, "The environment a target actually gets", has diagrams of every
source of every variable, in order, and of the parts of `PATH` under each runner.

**The host's directories are not on that list.** A target sees what it declares and
heph's builtins, and nothing else. A binary of the host that a recipe does not declare
is not in its cache key. A recipe that calls one fails with `command not found`,
instead of passing only on the machines that have it. A workspace that needs host
directories names them in the `path:` option of the driver.

The shell is an exception, on purpose. `bash` is an implementation detail of the
*driver*, not something that the target declared:

- **For a local spawn**, the driver finds `bash` on the **ambient** `PATH`, which is
  that of the environment where heph itself was launched. It then spawns `bash` by
  absolute path. An absolute program starts whatever the child's `PATH` is, so the
  shell starts, and the recipe inside it still cannot reach an undeclared binary of
  the host.
- **Under a runner**, the driver does not resolve the shell. A container has its own
  filesystem, and an absolute path from heph's `PATH` does not exist inside it. The
  shell must come from the environment that the target runs in, which is what you ask
  for when you name a runner.
- **The recipe can call `bash` itself** (`bash -c`, a `#!/usr/bin/env bash` script).
  The driver links that same shell, and only it, into a sandbox directory on the
  target's `PATH`. The directory comes after the environment and before the builtins,
  so a declared `bash` still wins.

This exception must never cover the `argv[0]` of the `exec` driver, which *is* the
command of the target. If the driver looked for it on the ambient `PATH`, undeclared
binaries of the host would be reachable again.

The interactive shell from `--shell`, on a driver with no shell mode of its own, is
the other exception: it gets the host's directories. A person uses it to look around,
and a session with no `ls` on `PATH` would be useless. It builds nothing and reaches no
cache key, so there is no reason to keep the host out.

A Go module fetch also gets the host's directories, because `go` has to find `git`,
and `git` has to find `ssh` and credential helpers. See
[Fetching Go modules](GO_MODULES.md).

A runner supplies the environment that its targets run in, `PATH` included. heph does
not add the driver's search path under a runner, for the same reason that it does not
add the host's directories locally. A `wrap` runner that names no `PATH` gives its
targets only their declared tools and, where the shim directory is reachable, the
builtins.

The shell is not in the cache key. With the resolved path in the key, machines whose
`bash` is in different places could not share the remote cache. A shell that heph
provides would solve this. Without one, this is a known gap, and the bash 3.2 of macOS
is the largest difference that remains between the two OSes.

**A target's own tools always win.** A recipe that provides its own `sed` gets that
`sed`. The builtins never replace a tool that the target declares.

**The builtins also never replace a tool of the environment that a target names.**
heph *supplies* them, and the target did not *declare* them, so they only fill a gap. A
workspace that names a devenv or nix runner pinned the `sed` of that environment on
purpose. uutils and GNU do not have the same `sed`. If heph's came first, the target
would get another tool than its cache key claims, and nothing would report it. Without
a runner, no environment comes before the builtins. They exist for that case, a host
that nobody manages.

This order also decides what happens in a container, without a capability flag. heph
adds the suffix to the environment of the process that *it* spawns. The suffix
therefore never reaches a runner that passes the environment on in another way: `oci`
turns it into `docker exec -e KEY=VALUE` arguments. This is correct, because the shim
directory is a host path with symlinks to a binary for the platform of the host, and a
container has another filesystem. A target in a container gets its declared tools and
the utilities of the image.

## The shim directory

heph creates it on first use, once per (toolbox version, binary path), under the
`home_dir` of the config. By default it is `.heph/coreutils/v<version>-<hash>/bin`. It
has one symlink per applet, which points at the `heph` binary.

The hash covers the path of the binary because the shims point at a *specific* heph.
Two installations that share a home must not share a set of shims. A self-update that
rewrites the binary in place keeps the same path, and the symlinks stay correct.

The cost per sandbox is one more `PATH` entry. heph writes nothing per target, stages
nothing, and has nothing to remove. After the first use, resolving the directory costs
one `stat`.

Concurrent builds are safe. The content is a pure function of the name of the
directory, so a directory that has content is always complete. A builder stages into a
unique directory beside it and renames that. A builder that loses the race does no
harm, because the content of the winner is identical.

The shims are symlinks for these reasons:

- A wrapper script would cost a second process per invocation. It would also need the
  `/bin/sh` of the host, and the toolbox exists to remove such dependencies.
- A hardlink does not work across filesystems, and goes stale.

## The cache key

`COREUTILS_VERSION` in `crates/coreutils` is the identity of the toolbox. When the
toolbox is on, it is in the def hash of every `exec`/`bash` target. `tmpl` renders
through `crates/template`, so its output also changes with `TEMPLATE_FORMAT_VERSION`.
The exec driver puts that version in the def hash too. The pin test of the template
crate fails when the renderer changes.

The utilities are on a target's `PATH` although the target does not declare them.
Nothing can tell which of them a shell command invokes without parsing it. The def hash
must therefore hold the identity of the whole toolbox. This has a result that is
accepted on purpose:

> **Bumping `COREUTILS_VERSION` invalidates every exec target in every
> workspace.** Decide it as part of a release, not as a routine change.

Bump it on any change of behaviour that a user can observe: an applet that is added or
removed, an upstream upgrade that changes output, a fix to a hand-written part. While
the toolbox is off, heph hashes nothing of it. A workspace that opts out keeps the keys
that it would have without this feature.

If heph cannot resolve the shim directory, it fails with an error, on purpose. If it
continued without the builtins, the target would run with the utilities of the host
while its cache key claims heph's. The build would be wrong and nothing would report
it. The version in the key exists to prevent exactly this.

## The applets

The applets come from these sources:

- 54 MIT-licensed [uutils/coreutils] crates, which upstream tests against the GNU test
  suite;
- `find` and `xargs` from [uutils/findutils];
- a `grep` on ripgrep's search engine;
- a `which` on the `which` crate;
- `sed`, `tmpl`, `tar`, `gzip`, `gunzip` and `zstd`, which are written in
  `crates/coreutils` (see below).

To add one, add a line to the `applets!` table in `crates/coreutils/src/lib.rs` and its
crate to `Cargo.toml`. Bump `COREUTILS_VERSION` too, or
`the_version_pins_the_applet_set` fails.

heph ships a utility for one of two reasons:

* **Divergences.** Its behaviour or flags differ between the GNU and the BSD tools, or
  one of them does not have it, and build recipes use it (`install`, `sed`, `sort`,
  `tar`, …).
* **Basics.** It is so basic that without it a recipe cannot run in the sandbox, or a
  person cannot look around from `--shell`: `ls`, `pwd`, `test`, `which`, `printenv`,
  `du`, `od`, `truncate`, `cksum`, `b2sum`, `yes`, `unlink`, and
  `id`/`whoami`/`groups`. The host's directories are not on a target's `PATH`. Without
  these utilities, a recipe, or an engineer who inspects one, cannot even list the
  files that it was given.

Some of these report facts about the machine, not the build:

- `id`/`whoami`/`groups`: who runs it.
- `du` and `ls -l`: allocation, owner, mtime.
- `pwd`: the sandbox path.
- `which`: the shim path, which differs per installation.

The *value* is that of the host. The *format* is that of GNU on both OSes. For example,
`du` counts 1K blocks on macOS too, where the `du` of the system counts 512-byte
blocks. heph ships them because they are basic. None of them reports a fact that a
target could not already read (`$UID`, `stat -c %U`, `$PWD`, `command -v`).

But they make a mistake easier to miss. If such a value reaches the **output** of a
target, it is outside the cache key. For example, a macOS laptop (uid 501) runs
`docker build --build-arg UID=$(id -u)`. heph then serves the result to a Linux machine
(uid 1000) under the same key.

- When the value belongs in the output, pass it through the target's `env` or
  `pass_env`. These are hashed, unlike the `runtime_*` variants, so the value is part of
  the key. Or mark the target `cache = False`.
- A use only at run time is fine: `docker run --user "$(id -u):$(id -g)"` leaves nothing
  in an artifact.

Under an `oci` runner, heph's applets are not on `PATH` at all (see `EXEC_RUNNERS.md`).

heph does not ship these, on purpose:

- `awk`/`perl`/`python`: a language is too large to implement as an applet.
- `curl`/`wget`: the `http_fetch` driver already fetches, and its fetches are hermetic
  and cacheable.
- `git`, `hostname`, `df`, and anything interactive.
- `uname`/`arch`: `-m` is `arm64` on macOS and `aarch64` on Linux. One value for both
  would change recipes that already test for it.
- `dd`: its `iflag`/`oflag` values `direct`, `dsync`, `sync`, `nocache`, `noatime` and
  `nofollow` are Linux-only upstream. `SIGUSR1` prints progress on Linux but kills it on
  macOS.
- `split`: `--filter` runs the host's `/bin/sh`, and this toolbox exists to remove that
  dependency.
- `[`: uucore takes the name of the utility from the real `argv[0]`, so
  `heph __coreutils [` would not require the closing `]`. Recipes use the `[` builtin of
  the shell.

`diff`/`cmp` are not planned. The `diffutils` crate exposes its algorithms but keeps its
CLI in a private `main`. heph would have to implement the argument parsing again, for
the two least useful utilities of the set.

### `which`

`which` searches the `PATH` that it was given. Inside a target, that is the target's
`PATH`, builtins included. It therefore answers "which program on this target's `PATH`",
not "what is on this machine".

The builtins of a shell come before `PATH`. In a bash target, `which printf` names
heph's shim, but bash runs its own builtin, from the host's shell. To find out what a
recipe runs, use `type -a printf`.

It follows BSD `which`, which macOS ships:

- `-a` prints every match, and `-s` gives only the status.
- Options come only before the first name.
- A name that contains `/` is checked as given and printed verbatim.
- The exit code is 1 unless every name is found. Usage errors exit 1 too.

There is one difference: a match through a *relative* `PATH` entry is printed absolute.

### `tmpl`

Prefer the `template` rule (`TEMPLATE.md`): it declares its inputs and outputs, and it
needs no subprocess. `tmpl` exists for what the rule cannot express: to fill in a file
*during* a recipe, from values that the recipe computed. The alternatives for that are
`sed -i` and `envsubst`.

The usage is `tmpl [-i IN] [-o OUT] [--set NAME=VALUE]... [--env]`. By default it reads
stdin and writes stdout. `--set` wins over `--env`, because `--env` supplies the whole
environment, and each `--set` is written on purpose.

`crates/template` does the rendering for both `tmpl` and the rule. The two therefore
have the same limits, for example on whether a template may read `/etc/passwd`.

### `sed`, and the BRE translation

`sed` has the largest difference in the set. GNU's `-i` takes an *optional* attached
suffix, and BSD's requires a separate one. `sed -i 's/a/b/' f` therefore edits the file
on Linux. On macOS it takes the script as the suffix, and `f` as the script. heph takes
the GNU form. It refuses the BSD form (`sed -i '' …`) with an error that gives the fix.
Otherwise it would take `''` as the script and do nothing, without a message.

No POSIX sed in Rust can be embedded, so heph has its own, on the `regex` crate. That
crate has **no backreferences and no lookaround, by design**. heph's sed therefore
*rejects what it does not support, and never approximates it*. An unsupported construct
is an error that names the construct, never a different match.

heph supports basic regular expressions: it translates them to the extended syntax that
the regex engine reads. `\(` becomes `(`, and a bare `+` becomes `\+`. Bracket
expressions stay as they are, because neither set of rules applies inside them. Without
the translation, the most common form in real scripts, `s/\(a\)\(b\)/\2\1/`, would not
compile. heph would then reject almost every script.

heph supports:

- the commands `s` (with `g`, `p`, `i`, and a numeric flag), `y`, `d`, `p`, `q`, `=`,
  `a`, `i`, `c`;
- addresses by line, `$`, `/re/`, ranges and `!`;
- the options `-n`, `-e`, `-f`, `-i[SUFFIX]`, `-E`/`-r`;
- both `a text` (GNU) and `a\` + newline (BSD), so that one script runs on both hosts.

heph refuses command groups (`{ … }`), because it would support them only in part.

An in-place edit writes to a temporary file in the same directory, and then renames it.
If heph truncated the file and then wrote it, a failure between the two would lose the
file, which can be a user's source.

### `grep`, and where it departs from GNU

heph's grep uses `grep-searcher`/`grep-regex`, the engine of ripgrep. It has its own
parser for the POSIX flags (`-EFivnclLqwxrhHs`, `-m`, `-e`, `-f`, `--`). It differs from
GNU in two ways, both on purpose:

* **No `-P`.** The `regex` crate has no backreferences or lookaround, by design. `-P`
  fails with that explanation and not with "invalid option", because the user must
  rewrite a pattern that needs it.
* **No colours, ever.** The output goes into build logs, and programs parse it. With a
  `--color=auto` that looks at the tty, the behaviour of a recipe would depend on how it
  was invoked.

The argument parser is hand-written and does not use clap, because `grep -e -v file`
must take `-v` as the *pattern*. grep always counts line numbers and prints them only
under `-n`. The `UTF8` sink asks every match for its line number, and fails if the
searcher does not count them.

### `tar`, `gzip`/`gunzip` and `zstd` — reproducible by default

For these applets, the hosts differ in the *bytes* of the output, not only in flags:

- GNU tar and bsdtar do not both have `--transform`, `--sort`, `--owner` and `--mtime`.
- `gzip` writes the name of the source file and its mtime into the header, unless you
  tell it not to.
- Neither host installs `zstd` by default.

An archive of the same tree, made twice on two machines, should have the same bytes.
With the tools of the host it does not: the same content, gzipped a second later, gives
a different file. The reproducible settings are therefore the **defaults**, and nobody
has to remember a flag:

* entries are sorted by path, so the archive does not depend on directory order;
* uid/gid are 0 and owner *names* are empty, so it does not depend on who built it;
* the mode keeps only the executable bit, because the rest comes from the umask;
* the mtime is `SOURCE_DATE_EPOCH` when set, otherwise 0;
* the gzip header has no name and no timestamp.

No flag turns any of this off, on purpose. A recipe that needs a non-reproducible
archive has a bug.

`tar -c` writes through the writer of `crates/archive`, which the `archive.create`
driver also uses ([ARCHIVE.md](ARCHIVE.md)). With the same mtime, the two give the same
bytes.

The applets detect the compression from the magic bytes, not from the file name. A
`.tar` that is in fact gzipped therefore still extracts.

### `find` and `xargs`

These are thin adapters on findutils. The entry points of findutils take `&[&str]`, so
heph refuses a non-UTF-8 argument with an error that names it. GNU `find` accepts any
bytes in a path, and this one cannot. A lossy conversion would search a *different* path
than the one asked for, which is worse than an error.

## One process per invocation

`uucore` keeps the exit code in a process-global, and an applet owns stdout and may call
`exit`. This is safe because every invocation is its own process. For the same reason,
the engine must never call `hcoreutils` in-process. The tests of the crate take a lock
and reset that global explicitly.

heph dispatches to an applet at the top of `main()`, before logging, clap, the
self-update check and any runtime. This matters because a build may invoke `cp`
thousands of times, and each one is a new `heph` process.

[uutils/coreutils]: https://github.com/uutils/coreutils
[uutils/findutils]: https://github.com/uutils/findutils
