# The `nix` driver

The builtin `nix` driver makes programs from nixpkgs available to targets, the
same versions on Linux and macOS. It is part of heph: there is no plugin to
add to `.hephconfig`. The machine that runs a `nix` target needs `nix` on
heph's `PATH`.

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/b6018f87da91d19d0ab4cf979885689b469cdd41"

target(name = "rg", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.ripgrep"], programs = ["rg"])
```

```python
target(
    name = "todos",
    driver = "bash",
    deps = [glob("src/**")],
    tools = "//tools:rg",
    run = "rg TODO src > $OUT",
    out = "todos.txt",
)
```

Each program becomes one output, `bin/<program>`, in a group of the same name.
The output is a small script that runs the program from the machine's nix
store. A target with several `programs` can be used whole, or one program at a
time with `//tools:env|rg`.

## Options

| Option | Default | |
|---|---|---|
| `nixpkgs` | required | The flake reference the packages come from. [Pin a full commit](#pinning). |
| `packages` | required | Nix expressions, each spliced into a nix list with `pkgs` in scope: `"pkgs.ripgrep"`. Put a function call in parentheses: `"(pkgs.python3.withPackages (p: [ p.requests ]))"`. |
| `programs` | required | The programs to expose, by their name in the packages' `bin/`. |
| `system` | the machine's | The nix system to take packages for, e.g. `"aarch64-darwin"`. |
| `allow_import_from_derivation` | `True` | Whether evaluating the packages may build something and read the result. `False` makes nix refuse it. |
| `cache` | see [below](#caching) | `"key_on"`, `"inputs"` or `"output"`; `"remote"`, `"hashout"` or `False`; and `"history"`, how many revisions to keep locally. |
| `resources` | 1 cpu | What the target reserves while it runs ([RESOURCES.md](../RESOURCES.md)). |

## Pinning

Write the full 40-digit commit in `nixpkgs`. To find the one a branch is at,
read the `Revision` line of:

```console
$ nix flake metadata github:NixOS/nixpkgs/nixos-unstable
```

These forms count as pinned, with `<commit>` as 40 lowercase hex digits:

- `github:<owner>/<repo>/<commit>` or `github:<owner>/<repo>?rev=<commit>`
- `git+https://<host>/<path>?rev=<commit>` and `git+ssh://…?rev=<commit>`

`dir` and `narHash` may be added to any of them, and `ref`, `shallow` and
`submodules` to the `git+` ones.

Everything else counts as unpinned, even where nix itself would call it
locked: a branch, a tag, a short commit, `gitlab:`, `sourcehut:`, a tarball
URL, a local path, or a registry name such as `nixpkgs/<commit>`, which each
machine can point at another repository. A wrong "unpinned" costs time. A
wrong "pinned" could serve results built with other packages.

A target is also unpinned when a `packages` entry can fetch something on its
own, that is when its text contains `builtins`, `getFlake`, `fetchTree`,
`fetchGit`, `fetchTarball` or `fetchMercurial`. nixpkgs' own fetchers that
take a hash, such as `pkgs.fetchFromGitHub`, are fine.

Two commands show where a target stands. `heph log //tools:rg` prints the log
of an unpinned target's last run, which has the
[line to paste](#why-an-unpinned-target-still-runs-nix).
`heph inspect hashin --inputs` on a dependent says `keyed_on=inputs` for a
pinned one.

## Caching

`cache` takes a dict with `key_on`, `remote` and `history`; local caching is
always on. The scripts name paths in this machine's nix store, which another
machine may not have, so they never go to the remote cache: `"remote": False`
changes nothing, and `"remote": True` is refused. `"remote": "hashout"` sends
[their hashes](#sharing-the-hashes-of-the-scripts). `key_on` chooses
[what dependents are keyed on](../CACHE_KEYS.md#what-dependents-are-keyed-on-cachekey_on):

| `nixpkgs` | Default `key_on` | Dependents are keyed on | nix runs |
|---|---|---|---|
| pinned | `"inputs"` | the `nix` target's options | only where something that needs the program runs, or its files are used |
| unpinned | `"output"` | the scripts it wrote | on every machine that needs a dependent |

So with a pinned commit, a machine whose dependents are all in the remote
cache runs no nix and downloads no packages. Keep nix installed there all the
same, in CI too: it runs as soon as one dependent is not in the cache, or a
cached one's files are used
([when exactly](../CACHE_KEYS.md#when-an-inputs-or-hashout-target-runs)).

`{"key_on": "output"}` on a pinned target gives it the behaviour of an
unpinned one. `{"key_on": "inputs"}` on an unpinned target is refused, with
the pinned form to write.

### Sharing the hashes of the scripts

`{"remote": "hashout"}` on a pinned target sends the hashes of the scripts to
the remote cache, without the scripts, and keys dependents on them. A machine
that finds them there runs no nix either. Choose it to have dependents rerun
only when a script they use changes, and to be warned when a machine gets
other store paths than the one that published. It needs a remote cache that
some machine writes to, and nix runs where no hashes are found
([what happens on a difference](../CACHE_KEYS.md#when-published-hashes-differ),
[how to see why it ran](../CACHE_KEYS.md#where-the-hashes-of-a-hashout-dep-come-from)).

Switching to `"hashout"` does not run nix where the target is already cached,
and only a run publishes. Run `heph run --force //p:t` once, on a machine that
can write to the remote cache.

`"hashout"` is refused on an unpinned target, with the pinned form to write,
and beside `"key_on": "inputs"`, under which nobody would read the hashes.

### Why an unpinned target still runs nix

`nixos-unstable` names one commit today and another tomorrow, so the option's
text does not say which packages a machine gets. Keying dependents on that
text would serve results built with old packages and never notice. The only
safe key is what nix really produced, and finding that out takes a nix run on
each machine. The target's log says so, with the line to paste:

```
nix runs on every machine that uses this target, because `nixpkgs = "github:NixOS/nixpkgs/nixos-unstable"` does not name one full commit; to pin what this run used: nixpkgs = "github:NixOS/nixpkgs/<commit>"
```

An unpinned branch is also looked up only when the target runs. A machine that
has it cached stays on the commit it found then, until you run the target with
`--force`.

## Limits

- **A pinned target trusts the commit.** Two machines can still get different
  programs from it, through another nix version or a package that does not
  build the same way twice. They share dependents' results all the same, and
  nothing notices ([CACHE_KEYS.md](../CACHE_KEYS.md#differences-nobody-notices)).
  Installing another nix reruns neither a pinned target nor its dependents.
  With `"hashout"`, heph compares the scripts whenever nix runs, so it notices
  another store path, but not other contents under the same one.
- **Some of `nix.conf` is overridden, the rest applies.** A pinned target is
  evaluated with `--pure-eval`, with
  `allow-unsafe-native-code-during-evaluation` set to `false` and
  `plugin-files` set to nothing, so that those settings cannot change which
  packages are chosen. Everything else, such as substituters, is used as it is.
- **Generated files can name a missing store path.** A cached
  `codegen = "copy"` output is written to the tree without running nix.
- **Not a `runner`.** A target with `"key_on": "inputs"` or
  `"remote": "hashout"` cannot be one. A runner built with a `nix` target can.

## Upgrading from a heph without `cache` on `nix`

A pinned `nix` target runs once more and its dependents rebuild once, since
what they are keyed on changed. An unpinned one keeps its key, so neither it
nor its dependents run again.

## Garbage collection

heph keeps a link to each target's packages in `<home>/nix-gcroots/`
(`.heph/nix-gcroots/` by default), so `nix-collect-garbage` leaves them alone.
If they are deleted anyway, heph notices that the store path is gone and runs
the target again.
