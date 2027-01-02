# The `nix` driver

The builtin `nix` driver makes programs from nixpkgs available to targets. The
versions are the same on Linux and macOS. The driver is part of heph, so there
is no plugin to add to `.hephconfig`. The machine that runs a `nix` target needs
`nix` on heph's `PATH`.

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
| `packages` | required | Nix expressions, such as `"pkgs.ripgrep"`. heph writes each one into a nix list with `pkgs` in scope. Put a function call in parentheses: `"(pkgs.python3.withPackages (p: [ p.requests ]))"`. |
| `programs` | required | The programs to expose, by their name in the packages' `bin/`. |
| `system` | the machine's | The nix system to take packages for, e.g. `"aarch64-darwin"`. |
| `allow_import_from_derivation` | `True` | Whether evaluating the packages may build something and read the result. `False` makes nix refuse it. |
| `cache` | see [below](#caching) | A dict. `"key_on"` is `"inputs"` or `"output"`. `"history"` is how many revisions to keep locally. |
| `resources` | 1 cpu | What the target reserves while it runs ([RESOURCES.md](../RESOURCES.md)). |

## Pinning

Write the full 40-digit commit in `nixpkgs`. To find the current commit of a
branch, read the `Revision` line of:

```console
$ nix flake metadata github:NixOS/nixpkgs/nixos-unstable
```

These forms count as pinned, with `<commit>` as 40 lowercase hex digits:

- `github:<owner>/<repo>/<commit>` or `github:<owner>/<repo>?rev=<commit>`
- `git+https://<host>/<path>?rev=<commit>` and `git+ssh://…?rev=<commit>`

You may add `dir` and `narHash` to any of them, and `ref`, `shallow` and
`submodules` to the `git+` ones.

Everything else counts as unpinned, even where nix itself would call it locked:

- a branch, a tag or a short commit
- `gitlab:` or `sourcehut:`
- a tarball URL or a local path
- a registry name such as `nixpkgs/<commit>`, which each machine can point at
  another repository

A wrong "unpinned" costs time. A wrong "pinned" could serve results built with
other packages.

A target is also unpinned when a `packages` entry can fetch something on its
own. That is the case when its text contains `builtins`, `getFlake`,
`fetchTree`, `fetchGit`, `fetchTarball` or `fetchMercurial`. The fetchers of
nixpkgs that take a hash, such as `pkgs.fetchFromGitHub`, are fine.

Two commands show whether a target is pinned:

- `heph log //tools:rg` prints the log of the last run. For an unpinned target,
  the log has the [line to paste](#why-an-unpinned-target-still-runs-nix).
- `heph inspect hashin --inputs` on a dependent says `keyed_on=inputs` for a
  pinned target.

## Caching

`cache` takes a dict with `key_on` and `history`. Local caching is always on.

The scripts never go to the remote cache, because they name paths in this
machine's nix store, which another machine may not have. So `"remote": False`
changes nothing, and heph refuses `"remote": True`.

`key_on` chooses
[what dependents are keyed on](../CACHE_KEYS.md#what-dependents-are-keyed-on-cachekey_on):

| `nixpkgs` | Default `key_on` | Dependents are keyed on | nix runs |
|---|---|---|---|
| pinned | `"inputs"` | the `nix` target's options | only where something that needs the program runs, or its files are used |
| unpinned | `"output"` | the scripts it wrote | on every machine that needs a dependent |

So with a pinned commit, a machine whose dependents are all in the remote
cache runs no nix and downloads no packages. Keep nix installed there anyway,
in CI too. nix runs as soon as one dependent is not in the cache, or the files
of a cached one are used
([when exactly](../CACHE_KEYS.md#when-an-inputs-target-runs)).

`{"key_on": "output"}` on a pinned target gives it the behaviour of an
unpinned one. heph refuses `{"key_on": "inputs"}` on an unpinned target, and the
error gives the pinned form to write.

### Why an unpinned target still runs nix

`nixos-unstable` names one commit today and another tomorrow, so the option's
text does not say which packages a machine gets. If dependents were keyed on
that text, heph would serve results built with old packages and never notice.
The only safe key is what nix really produced, and only a nix run on each
machine shows that. The target's log says so, with the line to paste:

```
nix runs on every machine that uses this target, because `nixpkgs = "github:NixOS/nixpkgs/nixos-unstable"` does not name one full commit; to pin what this run used: nixpkgs = "github:NixOS/nixpkgs/<commit>"
```

nix also looks up an unpinned branch only when the target runs. A machine that
has the target cached stays on the commit it found then, until you run the
target with `--force`.

## The CAs added to this machine

The nix commands that heph starts trust
[the CAs added to this machine](../EXEC_RUNNERS.md#the-cas-added-to-this-machine). heph
points `NIX_SSL_CERT_FILE` and `SSL_CERT_FILE` at its bundle. Your own
`NIX_SSL_CERT_FILE` then does not count, because the installers of nix set it in every
shell. To add the CAs of a file of your own, name it in `SSL_CERT_FILE` when you start
heph. On a machine with nothing to add, nix gets both variables as you set them.

No key and no output depends on any of this. The one exception needs
`allow-unsafe-native-code-during-evaluation = true` in your `nix.conf`: an unpinned
target can then run commands with `builtins.exec`, and those see the variables.
<!-- tested: crates/e2e/tests/nix_network.rs::nix_gets_the_added_cas_and_no_key_or_output_has_them -->

**The nix daemon does not get the bundle.** In a multi-user install, which is the usual
one, the commands of heph download only flakes, such as `nixpkgs`. The daemon downloads
the packages and the sources of builds, with its own CAs. If that fails with a certificate error,
give the daemon a file that has the public CAs and yours:

1. Set `ssl-cert-file = /path/to/cas.pem` in `/etc/nix/nix.conf`. The daemon must be
   able to read the file.
2. Restart the daemon: `sudo systemctl restart nix-daemon` on Linux,
   `sudo launchctl kickstart -k system/org.nixos.nix-daemon` on macOS. Some installers
   give the service another name.

`heph inspect network <addr> --check <host>` refuses a `nix` target, because heph does
not know the settings of the daemon. Without `<addr>`, it shows which CA signed the
certificate of the server.

## Limits

- **A pinned target trusts the commit.** Two machines can still get different
  programs from it: they may have different nix versions, or a package may not
  build the same way twice. The machines still share the results of dependents,
  and nothing notices ([CACHE_KEYS.md](../CACHE_KEYS.md#differences-nobody-notices)).
  Installing another nix reruns neither a pinned target nor its dependents.
- **Some of `nix.conf` is overridden, the rest applies.** heph evaluates a
  pinned target with `--pure-eval`. It also sets
  `allow-unsafe-native-code-during-evaluation` to `false` and `plugin-files` to
  nothing. So those settings cannot change which packages are chosen. Everything
  else, such as substituters, is used as it is.
- **Generated files can name a missing store path.** heph writes a cached
  `codegen = "copy"` output to the tree without running nix.
- **Not a `runner`.** A target keyed on its inputs cannot be a runner. But a
  runner may be built with a `nix` target.

## Upgrading from a heph without `cache` on `nix`

A pinned `nix` target runs once more and its dependents rebuild once, because
what they are keyed on changed. An unpinned target keeps its key, so neither it
nor its dependents run again.

## Garbage collection

heph keeps a link to each target's packages in `<home>/nix-gcroots/`
(`.heph/nix-gcroots/` by default), so `nix-collect-garbage` leaves them alone.
If they are deleted anyway, heph notices that the store path is gone and runs
the target again.
