# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Environment

This project uses [devenv](https://devenv.sh) for reproducible development environments. All development should happen inside the devenv shell.

```bash
devenv shell        # enter the dev shell (provides Rust toolchain, Go, buf)
```

### Build cache

Every `rustc` invocation goes through [kache](https://github.com/kunobi-ninja/kache)
(`RUSTC_WRAPPER`, set in `devenv.nix` — so it applies in CI too, which runs inside
this shell). It replaced sccache, which by design cannot cache "crates that invoke
the system linker" — `bin`, `dylib`, `cdylib`, `proc-macro` — i.e. the `heph`
binary, the plugin cdylibs, every proc-macro and every test harness.

- **Local** is a local-disk store only, at `~/.cache/kache` (Linux) or
  `~/Library/Caches/kache` (macOS), shared by every worktree. On a
  copy-on-write filesystem (APFS, btrfs, XFS-with-reflink) restores are
  reflinks, so a restored `target/` costs almost no additional disk. Since
  kache 2 a **daemon** (`kache-engine daemon run`) also serves local builds: a
  compile can start one for the store, and it stays up (no idle timeout by
  default) until `kache daemon stop`. Nothing depends on it locally — a compile
  that cannot reach it uses a local engine. A new worktree's `target/` is seeded
  from the others' (registry units, and incremental state for workspace crates;
  `KACHE_SEED_INCREMENTAL=0` turns the latter off).
- **One kache release per store.** `kache` and `kache-engine` are a pair from
  one release. A shell still on an older `devenv.nix` shares the store with a
  newer one; a newer client replaces an older release's daemon, and the store's
  index is migrated in place. After pulling a kache bump, restart every devenv
  shell, then `kache daemon restart`.
- **CI** points the same wrapper at the shared R2 bucket through a kache config
  file (`KACHE_CONFIG`, written by `.github/actions/setup-nix`) and starts the
  daemon. The remote is inert without the daemon: it owns remote lookups and
  background uploads. Each compiling job ends with `kache daemon stop`, which
  gives the upload queue 30s to drain (the command waits up to 35s and fails if
  it is still draining) before the runner is torn down.
- **Who writes**: kache only publishes from a push to a protected branch, so
  `master` writes `kache/v3`. A PR run reads `kache/v3`, then `kache-pr/v3`, and
  writes only `kache-pr/v3`: a PR's later pushes reuse its earlier ones, and
  nothing a PR compiled reaches `master`'s prefix. The prefix version moves
  with kache's cache-key version (`v3` is key version 35, kache 2.2).
- **C is not cached, on purpose.** `RUSTC_WRAPPER` is `kache-rustc`, a symlink
  to `kache`, because the `cc` crate would take a wrapper named `kache` as its C
  wrapper too. Fetching build scripts' ~490 C objects from R2 measured slower
  than compiling them (a warm run went from 30 to 37 minutes; `devenv.nix` has
  the numbers). Don't point `RUSTC_WRAPPER` back at `kache`.
- `kache report` counts every build-script *run* as a miss (`build_script_run`,
  ~100 per job, milliseconds each). Leave them out when reading a hit rate.
- A cache hit can still show up as a miss: the wrapper gives the daemon 3s per
  remote lookup (`cache.demand_timeout_secs`, default 3), and an R2 round trip
  over that compiles the crate instead. Misses at ~3,050 ms of overhead in
  `kache report` are these.
- To share CI's cache locally, write the same `[cache.remote]` table into a
  kache config file, export `KACHE_S3_ACCESS_KEY` / `KACHE_S3_SECRET_KEY`, and
  run `kache daemon restart` (a running daemon keeps the environment it
  started with).

`kache stats` for a summary (`--last-build` for the latest build), `kache monitor`
for a live TUI, `kache explain <crate>` to explain a miss, `kache key explain` /
`kache key diff` to compare one invocation's key inputs across hosts,
`KACHE_PROGRESS=verbose` for per-crate stderr lines, and `kache doctor` (`--probe`
for a real miss-then-hit) when something looks wrong. `KACHE_DISABLED=1` bypasses
it entirely.

### CI caches

CI keeps its other caches in the same R2 bucket, not in GitHub's cache, whose 10 GB per repository was full. `.github/workflows/r2-cache.sh` reads and writes them with `curl`.

| Entry (`ci-cache/v1/<name>`) | Holds | Key |
|---|---|---|
| `nix-<os>-<arch>` | the Nix store, the evaluated devenv shell and devenv (`nix-cache.sh`) | `devenv.lock`, `devenv.nix`, `devenv.yaml` |
| `cargo` | the sources of every crate in `Cargo.lock`, one entry for all platforms | `Cargo.lock` |
| `govet-go` | the Go build and test cache of `Build heph-govet` | `tools/heph-govet/**` |

- **Only `master` saves**; a PR reads. A bucket does not isolate branches as GitHub's cache does, so a PR that could save could change what a release is built from. `tests/root/r2_cache.rs` holds the condition on every save.
- Without an entry for the key, a job starts from the last one saved. A cache never fails a job: a missing or damaged one only makes it slower. `hit=none` in the log of a `Restore …` step is the sign.
- A fork's PR has no secret and starts cold.
- Nothing in CI deletes an entry. A lifecycle rule on the bucket does: delete objects under `ci-cache/` 30 days after upload. An entry that is still in use is then saved again by the next run on `master`.
- The hostname of every runner is set to `heph-ci`, because it is an input of the evaluated shell.

### Out of disk

`No space left on device` / `os error 28` (a plugingo-e2e Go download is often
the first to hit it) means the disk is full, not that the code regressed.
Free space, then re-run.

Where the space goes, measured on 2026-11-25 with 8 worktrees building at once:
- **Each worktree's `target/`: 12–25 GB that is its own, about 106 GB in all.**
  The 5–17 GB of incremental state per worktree is the largest part. The rest
  is the same crate built many times over: `cargo test -p A -p B` resolves
  features differently from another `-p` set, so each set builds its own copy
  of every shared workspace crate (21 of `engine` in one tree). A local devenv
  shell now resolves features for the whole workspace whatever `-p` selects
  (`enterShell` in `devenv.nix`), so test builds share one copy per crate. CI
  does not, and keeps building the release artifacts as plain cargo does.
  The trade-off: locally, a crate that uses a dependency feature it never
  declared still compiles, because another member turns it on. CI's `-p`
  shards are where that shows up. Fix it by declaring the feature, not by
  scoping the shard.
- **kache's store: about 10 GB, under 1 GB of it its own.** The rest is shared
  with `target/` dirs as reflinks.
- **Leaked test tempdirs in `$TMPDIR`**, if a test used `tempfile::tempdir()` where
  a run staged read-only trees (see `.claude/testing.md`).

**Measure before deleting.** `du` counts every reflinked file at full size, so it
overstates a `target/` and kache's store. `kache clean --dry-run` lists every
`target/` kache tracks with what removing it would really free.

In this order, each only as far as needed:

1. **Leaked test tempdirs.** Skip any touched in the last 3 hours, which a
   running test may own. `chmod` first: a read-only tree is why they leaked.
   ```bash
   T=$(getconf DARWIN_USER_TEMP_DIR 2>/dev/null || echo "${TMPDIR:-/tmp}")
   find "$T" -mindepth 1 -maxdepth 1 -type d -name '.tmp*' | while read -r d; do
     recent=$(find "$d" -mmin -180 -print -quit) || continue
     [ -z "$recent" ] && chmod -R u+w "$d" && rm -rf "$d"
   done
   ```
   Keep the `|| continue`: an age test `find` rejects prints nothing, and
   nothing reads as "old". `-newermt '-3 hours'` is GNU-only, and an agent's
   shell may run `find` as `bfs`, which rejects it. With that flag the loop
   once deleted every tempdir, live ones included.
2. **The `target/` of a worktree nobody is using**: `kache clean <worktree>`.
   First check that no session is working in it. `orca worktree list` lists the
   worktrees. `lsof +D <worktree>` showing a shell, `gh run watch` or
   rust-analyzer means someone is using it.
3. **Agent worktrees under `<worktree>/.claude/worktrees/`**, which orca does not
   track. Only one whose branch is pushed (`git rev-list --count @{u}..HEAD` is
   0), whose `git status` is clean and that has no live process: `git worktree
   remove <path>`.
4. **kache's store** keeps itself under its limit and frees space when the disk
   runs low, but it holds little of its own. `kache clean --cache` empties it
   and costs a cold build in every worktree; ask the user first.

Never delete:
- another session's active worktree, or its `target/` mid-build;
- anything under `<home>/codegen/` (see "Codegen index": losing the index
  changes answers);
- `~/.heph/sessions/` of a live run.

## Commands

```bash
cargo build                          # build
cargo test <test_name>               # run a single test by name

tst                                  # run all tests (excludes bin-e2e)
e2e                                  # binary end-to-end suite (see below)
lint                                 # lint
fix                                  # format & apply lint fixes
gen                                  # generate the plugin protocol's code (`tools/protogen`)
```

The `gen` script is a devenv-provided alias, assume its present. It must be run at the beginning of all sessions, and after a change to `proto/protocol` or `tools/protogen` (a build says so if you forget). It writes two ignored `generated/` directories of `crates/plugin-abi`, never committed. It regenerates the checkout it is run from (the cargo workspace around the current directory), not `$DEVENV_ROOT`, so in a worktree run it from inside the worktree; no `DEVENV_ROOT=` override is needed. A file that comes out the same is left alone, so running it again costs no rebuild.

`tst` is one `cargo nextest run`, then one `cargo test --doc`, because nextest does not run doctests. Both have `--no-fail-fast`, and it exits non-zero if either failed, so one red test binary does not hide the rest; extra args pass through to both. Locally `tst` is still the whole workspace (minus `bin-e2e`). Its body spelled out as `cargo test --workspace` or `cargo nextest run --workspace` is the same suite, and the gate holds it to the same `HEPH_FULL_SUITE=1` opt-in.

- `TST_SCOPE` replaces the whole crate selection (`--workspace --exclude bin-e2e`), e.g. `TST_SCOPE='-p engine -p e2e' tst`. CI uses it to split the suite by platform (see "What CI runs where" below).
- Only a test-name filter and `-- --exact|--skip|--ignored|--include-ignored|--nocapture` make sense as args. nextest rejects `-- --test-threads=N`; pass `-j N` before the filter instead.

`crates/e2e` and the root package link their integration tests into **one binary each**, so a file is a module, not a `--test` target: `cargo test -p e2e --test e2e clean::`, `cargo test --test root ci_gate::`. A few files stay separate binaries because they touch process-global state (`set_var`, re-exec, the child watcher); `tests/root/test_layout.rs` lists them and fails on a file that is neither declared in its `main.rs` nor on that list.

Debug builds carry line tables only, and dependencies no debuginfo (`[profile.dev]` in `Cargo.toml`): backtraces keep file:line, a debugger loses variables. `CARGO_PROFILE_DEV_DEBUG=full cargo build` restores full debuginfo for the workspace crates only; dependencies need `--config 'profile.dev.package."*".debug=true'` as well. A local mac shell sets `CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=packed` (`enterShell` in `devenv.nix`): each debug binary gets a `.dSYM` beside it, and no object files are left behind in `target/`.

`lint`, `fix`, `tst` and `e2e` are devenv scripts, and their text is **baked into the shell when it starts**. After editing `devenv.nix`, the running shell still has the old scripts. For example, a new crate added to `qualityCrateNames` is not format-checked, so `lint` is green locally and red in CI. Start a new `devenv shell` before trusting them.

`fix` can fail with "output file … is not writeable": kache restores `target/` as read-only reflinks. `cargo fmt --all` is the reliable way to format.

### `e2e` — testing the shipped binary

`e2e` runs `crates/bin-e2e`: black-box tests that spawn the **release binary and plugin cdylibs** as a child process, rather than linking the crates. It is the only way to cover things that have no in-process form — `dlopen` of a real cdylib, the TUI under a PTY, process exit codes, whether the binary launches at all on this host.

```bash
e2e                          # build the artifacts from this tree, then test them
e2e --test tui_pty           # one test file
e2e restores_the_terminal    # one test, by name substring
e2e -- --nocapture           # args after `--` reach cargo test
HEPH_E2E_FROM=dist e2e       # test an already-downloaded artifact set (what CI does)
HEPH_E2E_KEEP_DIST=1 e2e     # keep the staged artifacts instead of deleting them
```

Selecting a file needs `--test`. Everything after `e2e` is forwarded to `cargo test` verbatim, so a bare `e2e tui_pty` is a *test-name* filter — and no test in `tui_pty.rs` is named `tui_pty`, so it matches nothing, runs zero tests, and **exits 0**. A run that tested nothing is indistinguishable from a run that passed; always check the `running N tests` count.

One script, one code path — CI runs the same `e2e`, differing only in where the artifacts come from. Do not add a parallel script or inline the steps into the workflow.

Concurrency-safe: the suite stages into a `mktemp -d` unique to each run rather than a fixed path two runs would fight over, and fingerprints `release/` around the copy — if another build lands in that window, the run aborts rather than quietly testing the wrong binary. Keep it that way when editing the script; a fixed staging path reintroduces both.

There is no `CARGO_TARGET_DIR` override anywhere — every workspace uses cargo's own `target/`. Worktrees used to share one target dir so dependencies compiled once; kache does that properly now (keyed on content, shared across worktrees and machines, reflinked so a restored `target/` costs almost no disk), and the shared directory only bought concurrent builds writing to the same path. Scripts that need the path call `target-dir`, which asks cargo — don't reintroduce the env var, and don't assume `$DEVENV_ROOT/target`, which is wrong the moment a shell started in one checkout is used in another. Bare `target-dir` answers for `$DEVENV_ROOT` (for `run-release` against another project); a script that has just run `cargo build` calls `target-dir .`, the workspace it built. A bare one in `e2e` once built a worktree and then tested the main checkout's stale binaries, green; `tests/root/target_dir_script.rs` now fails on that.

It builds `--release`, so it is slow and disk-hungry on a cold tree. Don't run it reflexively: the `bin_e2e` CI job runs it on all three platforms on every push, and it gates `release`. Run it locally only when changing something it covers (the loader, the TUI, CLI exit codes, the `e2e` script itself) — and expect a full release build the first time.

`tst` excludes `bin-e2e` deliberately: those tests need staged artifacts and hard-fail without `HEPH_E2E_DIST`, so a suite that never ran can't read as a suite that passed. See `.claude/testing.md` for what belongs there versus `crates/e2e`.

### What CI runs where

- **Every platform** has a `Lint <os>/<arch>` and a `Test <os>/<arch>` check. `Test` runs the workspace minus `bin-e2e` and `plugingo-e2e`.
- **`plugingo-e2e`** runs on linux/amd64: compiled once (`Go E2E build`) and run in three shards (`Go E2E k/3`), whose run counts `Go E2E count` checks against the archive. On darwin/arm64 and linux/arm64, `Test` runs three of its test binaries (`testmain`, `devenv_host_toolchain`, `staged_toolchain`) and one test each of two more (`split_export`'s `split_binary_with_asm_and_x_sys_links`, and `race`'s `a_race_binary_links_and_detects_a_race`, which exists only on macOS) as Go smoke tests in the same `tst` pass: their scope keeps `plugingo-e2e`, and the `ci-go-smoke` nextest profile (`.config/nextest.toml`) filters the crate down to those. `.github/workflows/go-smoke-only.sh` first deletes the other test files from the runner's checkout, so that cargo does not compile them.
- **bin-e2e** runs on all three, and gates only promotion to mainline. Artifacts reach the pre-release as each build finishes.

- **`C layer <os>/<arch>`** and **`C layer Miri`** run the plugin interface's C layer under the sanitizers and Miri (`tools/c-layer/run.sh`, also by hand). They run every time, and pass at once when the run changed nothing they check: the `filters` of the `gate` job in `heph.yml` list those paths, and compare with `master`, not with the PR's base.
- **`Protocol frozen`** fails a PR that changes a merged part of the plugin protocol (`scripts/protocol-frozen.sh`, also by hand; what it holds is in `tools/protogen/src/frozen.rs`). It compares with `origin/master`, not with the PR's base. Like the `C layer` jobs it runs every time, and passes at once when nothing it holds has changed.

macOS runners are scarce, so only `Build`, `Test`, `Binary E2E darwin/arm64` and, with something to check, `C layer darwin/arm64` take one (`tests/root/ci_gate.rs` holds that list). `Lint darwin/arm64` runs on Linux: clippy never links, so `HEPH_LINT_TARGET=aarch64-apple-darwin lint` checks the macOS code from there, with zig as the build scripts' C compiler. That is the only cross lint; on a Mac, plain `lint` does the same check natively.

`Build` and `Test darwin/arm64` each run on the runner named by a repository variable, picked per job in the `gate` job (`<JOB>` is `BUILD` or `TEST`):

| Run | Variable |
|---|---|
| push to `master` | `MACOS_RUNNER_MASTER_<JOB>` |
| PR labelled `ci/premium-mac-runner-<job>` | `MACOS_RUNNER_PREMIUM_<JOB>`, for that job only |
| any other PR, or a push to any other branch | `MACOS_RUNNER` |

An unset variable falls back to `MACOS_RUNNER`, with a warning on the run; `MACOS_RUNNER` itself has no fallback. A fork's PR gets `macos-latest` for both, whatever its labels. `Binary E2E` and `Perf` always run on `macos-latest`. The labels cost money: only the user adds them. Adding or removing one does not restart CI: it applies from the next push. `ci/perf-test` does the same.

A red `Test darwin/arm64` or `Test linux/arm64` can be a Go smoke test: the failing test's name says so (`plugingo-e2e::testmain`, `plugingo-e2e::devenv_host_toolchain`, `plugingo-e2e::staged_toolchain`, `plugingo-e2e::split_export`, `plugingo-e2e::race`).

### Credentials

`docs/CREDENTIALS.md` (each vendor plugin's sources and presenters: `docs/plugins/<plugin>.md`). A credential is a target (`driver = "auth.credential"`)
declaring an identity, an ordered chain of ways to obtain it, and the shape it is
presented in; a consumer names it with `credentials = [...]`.

Read the doc before touching any of it. The two things to know going in: the
reference is an `Input` with `hashed: false, runtime: false`, so **nothing about
a credential can reach a cache key** and that exclusion is structural rather than
conventional — and the other half of the contract, that a presentation carries
material and handles but never anything that *selects content*, is a
**convention** the parser cannot check. A target whose output depends on which
identity ran it is not cacheable and says so with `cache = False`.

### Deferred values

`docs/DEFERRED_VALUES.md`. `${read://pkg:name}` in a driver option is the contents
of that target's single output, resolved by the host at run.

Two things to know going in. The host does **all** of it — the walk over
`TargetSpec.config`, the edge it appends after `parse`, the substitution — because
the two obligations a driver could have had both fail silently; a driver's whole
diff is `String` → `Deferred<String>`. And the def hash covers only the *kind* of
a `read` or `src` reference, never its address, while `hashin` covers the
producer's content, so `heph query` never builds and renaming a producer moves
no key. Only a `runtime_read` keeps its address there: what it reads is in no key.
A reference is refused in anything that shapes the graph or identity, and a
**runner spec is never deferrable**.

### Exec runners

Every subprocess heph spawns goes through `crates/execrunner`, never
`hproc::proc_exec` directly — `tests/root/execrunner_gate.rs` fails the build if a
driver starts to. A target can name a runner (`runner = "//tools/devenv:runner"`
on `exec`/`bash`, or the driver's `runner:` option workspace-wide) and its
command runs inside the environment that runner describes.

Read `docs/EXEC_RUNNERS.md` before touching any of it. The one thing to know
going in: a runner target's `fingerprint` is what makes a consumer's cache key
move when the environment does, and getting it wrong is a silently wrong build
in one direction and a permanent full-miss in the other.

### Builtin coreutils

heph ships 64 POSIX utilities inside the binary (`crates/coreutils`) and can put
them on every target's `PATH`, so `cp`/`install`/`sha256sum` behave the same on
Linux and macOS. On by default; `coreutils: false` on the `exec`/`bash` driver
opts out. The host's directories are **not** on a target's `PATH` — it sees its
own tools plus the builtins, and nothing else.

Read `docs/COREUTILS.md` before touching it. The one thing to know going in:
`COREUTILS_VERSION` is folded into every exec target's def hash when the toolbox
is on, so bumping it invalidates every exec target in every workspace — a
release-gated decision, not a routine one.

### Target resources

A target declares `resources = {"cpu": 2, "memory": "4G", "docker": 1}`
(an undeclared `cpu` costs 1; a driver advertises its own cost as an ordinary
`resources` entry the target's declaration overrides: 0.1 for the IO-bound
`http`/OCI/`go.download` drivers, 0 for `fs`/`relocate`); the engine admits executes so the sum
of what runs fits each pool's capacity, except a request needing nothing of a bounded pool, which is granted at once and uncapped (`.hephconfig` `resources:`, `-j`,
`--resource`, `HEPH_RESOURCE_<NAME>`). A target reads what it got only by
naming it, `${resource:<pool>}`; heph exports nothing to its environment.

Admission is not FIFO: a finished run's slot goes to the next waiter that
reserves the same amounts, any waiter that fits what is free starts, and the
oldest waiter is overtaken by at most 16 times its own need of a pool (never
more than 4 times the pool) before its pools drain for it. Start order follows
arrival only among targets reserving the same amounts.

Read `docs/RESOURCES.md` before touching it. The one thing to know going in:
nothing about resources reaches any hash — the declaration is driver config
kept off every def hash, the allotment is runtime-only — so **a target's
outputs must not depend on its allotment**, and a driver that folds its raw
config map into its def hash breaks that silently.

### Codegen index

A `codegen = "copy"` write-back records each file it wrote in
`<home>/codegen/index.db`; globs and fs `file` targets read that index plus the
root `.gitignore`'s managed section (`heph tool codegen gitignore`) to keep
generated files out of their inputs.

Read `docs/CODEGEN.md` before touching it. The one thing to know going in:
unlike `cache/`, losing the index **changes answers**, not just time, so no
clean, gc or prune may touch it, and a lookup only ever reads it — no engine
call, no def, no write — because it runs inside BUILD evaluation.

### Target timeouts

`timeout = "10m"` on an `exec`/`bash` target bounds its run. The driver only
moves it onto `TargetDef.timeout`; the **engine** enforces it around
`Driver::run` (`crates/engine/src/engine/run_timeout.rs`): cancel the run's own
token, wait a 10s grace, then abandon the run and fail the target.

Read `docs/TIMEOUTS.md` before touching it. The one thing to know going in: a
timed-out run must stay a *failure*, never a cancellation (`is_cancelled` false,
log kept, nothing cached; `ResultEnd.timed_out` is the typed signal), and like
`resources` the timeout must never reach a hash, nor the run (argv, env,
files). The clock covers only the target's process: a driver that arms the
run's `RunClock` (`exec`/`bash`) starts it after the spawn and stops it at the
exit, so staging inputs, runner preparation and collecting outputs are not
timed. A loaded plugin's driver can arm it too. A driver that does not is timed
over its whole `run`.

### The `template` driver

`template(name, src, out, vars)` renders a declared template with declared
variables, in-process (`crates/builtins/src/plugintemplate`). It exists so
filling in a config file does not have to go through `sed` and a shell.

Read `docs/TEMPLATE.md` before touching it. The one thing to know going in:
`vars` is hashed from a `BTreeMap` because it arrives as a `HashMap`, and
hashing it in iteration order would move the def hash on every run.

### Group-scoped dep keys

`docs/CACHE_KEYS.md` (what a key holds about deps) and `docs/GROUP.md`
(`:G|x` on a `group`). The one thing to know going in: a dep's unselected
output groups don't reach a consumer's key, so every reader of a dep goes
through `Engine::result_for` (a gate test holds it) — and `runtime_deps` are
staged into the build sandbox unkeyed. `heph inspect hashin --inputs` says why.
A dep with `cache.key_on = "inputs"` is keyed without having run here, so any
new path that runs a target or hands out its files must call `Engine::realize`
first, and never while holding that target's gateway.

### Recorded keys

`docs/CACHE_KEYS.md`, "A recorded key never changes". A red pin of a def hash, a
key or a hashout (`key_golden_k4`, `recorded_hashes/`, the constants beside the
drivers' tests) means the change is wrong: undo what moved it. Record a value
again only when what the target builds changed.

### Cache locks and cleanup

`docs/CACHE_LOCKING.md`: the target's gateway, the revision's read lock, and
when the blobs a rebuild replaced are deleted. The one thing to know going in:
a read lock only means "do not delete", so a rebuild must never write over a
stored blob, and **nothing may wait for a reader while it holds a lock**, or
two runs can wait on each other forever.

### Relocated files

`docs/RELOCATE.md`. `driver = "relocate"` (`crates/builtins/src/pluginrelocate`)
re-exports the files of one dep at other paths, zero-copy; a `group` only
collects deps. `heph.relocate.files(...)` relocates many deps as one set of
files, or one set per dict name and per `{package}`.

The one thing to know going in: where a file goes is a pure function of the
paths the dep emits and the target's options. The def hash holds the options and
never the dep's address, so a mapping that looked at a package, an address or
the order of the inputs would serve one build's files under another's key.

### Archives

The builtin `archive` plugin (`crates/plugin-archive`, over `crates/archive`)
has two in-process drivers: `archive.extract` unpacks one archive file into a
directory, `archive.create` packs `deps`' outputs into one archive file. The
`tar` coreutil writes through the same writer as `archive.create`.

Read `docs/ARCHIVE.md` before touching it. The one thing to know going in:
`archive.create`'s bytes must be a function of the deps' content and the def
hash alone — it reads no environment (not even `SOURCE_DATE_EPOCH`) and
stamps mtime 0 — and the unpacker treats every archive as hostile, so each
unpacking rule (no `..`/absolute paths, links resolved inside the output,
normalized modes, duplicates refused, bounded output) is a security property
with a unit test, not a nicety.

### GitHub release assets

`heph.gh.release_asset(...)` (`crates/plugin-gh/src/release.rs`) declares an
`http_fetch` of a release asset's download URL and, with `extract = True`, an
`archive.extract` that unpacks it (the builtin, named rather than linked into
the gh cdylib; see "Archives").
With `credentials` (a private repository) it goes through the API instead: an
uncached `http_fetch` of the release JSON, a `gh.asset_url` picking the asset's
API URL out of it, and an `http_fetch` whose `url` reads it (`${read://…}`).

Read `docs/GH_RELEASES.md` before touching it. The one thing to know going in:
the function only *declares* targets and must stay pure (no network, no
environment), and `asset_url` refusing a URL outside `api_url` is a security
property: the credentials are sent to whatever URL it writes.

### Hosted plugins

Every `path:`/`url:` plugin is a manifest (`manifest: 1`): a name, a
version, `assets` (each a set of per-platform variants fetched by `url` with a
mandatory `checksum`, or `local` in place) and `entries` naming the host that
runs each component: `core.native` (the engine's cdylib loader) or
`buildfile.starlark` (Starlark plugins, functions only). The parser is
`crates/engine/src/engine/plugin_load/manifest.rs`, loading and hosts
`plugin_load.rs`/`plugin_host.rs`, the content-addressed store
`crates/plugin-store` (`~/.heph/plugins/store`), `//@heph/plugin` asset
targets `plugin_files.rs`, the Starlark host
`crates/plugin-buildfile/src/pluginbuildfile/scripted.rs`, and the CLI
`heph tool plugin list|pack|add|check` (`src/commands/tool/plugin/`).

Read `docs/PLUGINS.md` before touching it. The one thing to know going in:
**nothing about where or how a plugin was installed reaches a hash**: not its
version, url (as written or resolved), store key or store path. A plugin
function's output is hashed as the targets it declares, and the one
plugin-derived identity is a `//@heph/plugin` asset target's hashout, which
binds the file's out path to the store-key preimage taken from the manifest
(checksum, encoding, executable, unpack versions), never to the url or the
downloaded bytes. A mirrored release must not miss; a re-published asset must.

### The plugin protocol

heph and a loaded plugin exchange protobuf messages (`proto/protocol`) over a
small C interface (`crates/plugin-abi/include/heph_plugin.h`). A plugin that was
built once keeps loading, forever.

Read `docs/PLUGIN_PROTOCOL.md` before touching either. The one thing to know
going in: **what is on `origin/master` never changes, you only add**. An
addition takes the next protocol number and a named feature that says what a
side without it does. There is no version to bump and no routine break: a line
in `crates/plugin-abi/protocol/exceptions.txt` is the owner's decision alone.

### Failure outputs

A failed target's slot (`<home>/failures/<addr-key>/`) holds its `log.txt`, its
`failure_out` matches under `out/`, and `fixes.txt` when an `in_place` run wrote
fixes back while failing. `heph inspect failure <addr>` prints where they are;
after a failed `heph run`, an agent calls `heph inspect failure --json <addr>`
(`null` when nothing is recorded).

Read `docs/FAILURE_OUTPUTS.md` before touching any of it. The one thing to know
going in: **nothing about failure outputs reaches a hash** — not `failure_out`,
not the codegen mode, not the bytes a failure keeps — and `in_place` now writes
back after an exit code from 1 to 127, so an `in_place` transform must be
idempotent.

### Attached targets

A target's `doc`, `params` (`heph.core.param()`), `attach`
(`heph.core.attach(...)`) and `endpoints` say what it is for, where it sits in
a file and on which ports it serves a debugger; a required param makes it a family that selections skip. `heph
inspect file <path>[:line]` and the editor's lenses list the targets attached
to a file and the command each runs; plugin-go declares Go's.

Read `docs/ATTACH.md` before touching it. The one thing to know going in:
**nothing of `doc`/`params`/`attach`/`endpoints` reaches any hash** — they ride
beside the spec as `TargetMeta`, which no driver receives (only a bound
param's *value* is substituted into the config) — and **only
`Engine::file_targets` scans files**: `heph inspect file` and the LSP are its
only callers, so the CLI and the editor cannot disagree.

### Go `test_gen`

`test = {"gen": {...}}` in a go `provider_state` adds a `test_gen` target that
runs the package's tests and writes the declared files into the tree
(`crates/plugin-go/src/plugingo/test_gen.rs`). Read `docs/GO_TEST_GEN.md` before
touching it. The one thing to know going in: its definition comes from
`provider_state` alone, **never from which files exist**, and `gen` never moves
the key of `test`.

### Sessions

Every heph process running under `tui::run_app` records itself to
`~/.heph/sessions/<id>/` (`meta.json`, a `lock` held while alive,
`events.ndjson`, `status.json`), so another terminal can `heph session
list|show|attach|inflight` it. `HEPH_NO_SESSION=1` makes the session
private, not absent: it still records, into an unlisted
`~/.heph/private-sessions/<id>/` no other terminal can find, removed when the
run ends. `--raw` records nothing. The `crates/bin-e2e` `sessions` files test
it as a second terminal would.

Read `docs/SESSIONS.md` before touching it. The one thing to know going in:
recording must **never change or slow the build** — a recorder failure stops
the recorder, not the run — and the session id must **never reach a target's
environment** (no `set_var`: a session runner or `pass_env = ["*"]` would
carry it into targets).

### The BUILD-file LSP

`heph tool build-lsp` (`crates/plugin-buildfile/src/pluginbuildfile/lsp`) owns its
loop and vendors `starlark_lsp`'s analysis modules (`crates/vendored-starlark-lsp`,
divergences in its `NOTICE`).

Read `docs/LSP.md` before touching it. The one thing to know going in: every
heph answer derives from `site.rs`'s one classification of the cursor, computed
from tokens so it holds on a broken document. A feature that scans the text
itself, or depends on the file evaluating, brings back the bugs this design
removed. A site kind ships with its editor-shaped test in `tests/lsp.rs`.
`heph tool build-lsp --explain FILE:LINE:COL` prints the classification.

### BUILD-file checks

`docs/BUILDFILE_CHECKS.md`. Every package with a BUILD file gets
`build-lint-check` (static typecheck of def bodies, never top-level code),
`build-format-check` and `build-format`, built by one `plugin_parts` factory.

The one thing to know going in: the lint driver **never resolves a load**.
The provider's parse-only walk resolves each edge once, through evaluation's
own resolver, and passes the edges in the def. Resolving again inside the
sandbox gives a different answer from the same code. And nothing about
`requireTypeAnnotations` may reach an ordinary target's def.

### The `.hephconfig` schema

`docs/CONFIG_SCHEMA.md`. `heph tool config-schema` prints a schema derived from
`ConfigYaml` in `crates/config/src/schema.rs`; a type with a hand-rolled
`Deserialize` writes its schema by hand there. No copy of the schema is
committed; the command is its only source. The one thing to know going in: the
schema never rejects a config the parser loads, except a number or boolean
written into a string field, and `at_every_position_what_loads_validates` holds
every field, a new one included, to that.

### `heph-bench` — perf-regression harness

`crates/bench-corpus` (deterministic synthetic corpus generator) + `crates/bench` (`heph-bench` binary: `corpus`/`run inprocess`/`run dist`/`compare`). Times `heph` scenarios in-process (Tier A, no process spawn, no plugin cdylib) or against the real prebuilt binary + plugin cdylib (Tier B, the seam only a real `dlopen` can exercise), then decides regression from a baseline-vs-candidate comparison.

**Don't run it locally by default — let CI do it.** It exists to catch regressions across a baseline (N-1) and a candidate (N) build under controlled, repeatable conditions; a single local run competes with everything else on the machine and its noise floor makes one-off numbers unreliable next to CI's comparison. Run it locally only when absolutely necessary — reproducing a CI-reported regression, or developing the harness itself — or when explicitly asked to.

## Workflow

**Never run the whole test suite locally — not `tst`, not `cargo test --workspace`, whatever the change.** CI runs it on every push (on all three platforms); a local run only delays the push. That holds for engine-core, trait and caching changes too: a wide break shows up in CI.

Spot-run the tests of the crates the change touched, and of the crates it could have broken:

- **Touched:** every crate the diff changes.
- **Could have broken:** the crates that depend on a touched crate *and* rely on what changed — its public API, a trait's contract, a type's semantics, a default. A change that only moves code inside a function breaks nothing downstream; a changed `Provider`/`Driver` contract can break every provider and driver crate. List the direct dependents, then keep the ones that use the changed item:

  ```bash
  cargo tree --workspace -i <crate> -e normal,dev --depth 1 --prefix none   # who depends on <crate>
  rg -l '<changed_item>' crates src                                       # which of them use it
  ```

  Compile breakage in a dependent already shows in `lint` (clippy over the whole workspace, every target). The test run is for *behavior*: a dependent that still compiles but now does the wrong thing.
- **The end-to-end layer:** the `crates/e2e` / `crates/plugingo-e2e` test files that exercise the change. An engine-semantics change is covered there, not in the crate.

When that set is most of the workspace — a change in `core` or `model` reaches nearly every crate — keep the dependents that exercise the changed behavior and leave the rest to CI. That is still never the whole suite.

```bash
cargo test -p <crate> -p <dependent>      # touched and possibly-broken crates
cargo test -p e2e --test e2e clean::      # the e2e file covering the change (`<file>::`)
cargo test -p <crate> <test_name>         # one test while iterating
```

1. Make the change, with tests.
2. Run `lint` and the tests of the touched and possibly-broken crates.
3. Commit, push, open the PR — if the change depends on an unmerged PR, stack it (see below). CI takes it from there.

The same applies to subsequent pushes on an open PR: push the fix and let CI run the suite.

**With a review board running, sequence the fixes.** Fix a finding straight away only in code no pending reviewer covers; hold the rest until the slowest reviewer reports, then fix them together. Run `lint` and the tests of the touched and possibly-broken crates **once**, on the SHA you push. A run before the board, or before its last report, is invalidated by every later fix: one session ran the tests twice and still pushed a commit neither run covered, and rewrote one function three times for three reviewers.

A `PreToolUse` hook (`.claude/hooks/gate`, a Go program run with `go run`; tests are `go test` there) enforces this for agents:
- `tst` or `e2e` anywhere in a command is refused. `HEPH_FULL_SUITE=1` lifts the refusal. An agent uses it only for a spot run of `crates/bin-e2e` scoped to one file (`HEPH_FULL_SUITE=1 e2e --test <file>`) when the change touches what it covers (see `e2e` above) — never on `tst`, and never on a bare `e2e`.
- A foreground `sleep` of 30s or more is refused.
- `git push` and `gh stack submit` are refused unless `lint` passed on exactly HEAD's tree.
  - A red Lint job costs a whole CI round-trip to learn what `lint` would have said in a minute.
  - The hook rewrites each `lint` in an agent's command into a call back to itself. That call records the working tree, runs the real `lint`, and writes `<git-dir>/heph-lint-ok` only when `lint` exits 0.
  - Nothing is added to `lint` itself, which CI runs.
  - Any edit or commit after the run means running `lint` again. `HEPH_PUSH_UNLINTED=1` pushes anyway.
- A scripted edit is refused: `sed -i`, `perl -i`, or a python script that reads, replaces and writes. `HEPH_SCRIPTED_EDIT=1` is the opt-in, only for the compiler-verified exception under "Session economy".
- Nothing else is refused, but the model is told its context size once it passes 300k, and again at each further 100k. A subagent, which cannot `/compact`, is told from 200k to hand back.

The hook needs `go` on `PATH` (devenv provides it) and lets everything through without it.

### Stacked PRs

**Stack dependent work**, with the `gh stack` extension (`github/gh-stack`) — a change that cannot compile, or cannot be reviewed on its merits, without the one below it. Everything else branches off `master` in parallel: independent PRs review independently, merge in any order, and one being blocked doesn't block the rest. A recent effort produced ~20 PRs and exactly two of them needed a stack.

```bash
gh stack init -b master feat/base       # start a stack (adopts existing branches, bottom to top)
gh stack add feat/on-top                # start a dependent branch on top of the current stack
gh stack submit --auto                  # push branches, create/update the PRs, link the stack
gh stack view --short                   # the branches and each PR's state
gh stack sync                           # fetch, cascade-rebase onto trunk, atomic force-with-lease push
gh stack rebase                         # cascade rebase only; --continue / --abort for conflicts
gh stack link <pr-url> <pr-url>         # register already-open PRs as a stack, bottom to top, no local tracking
```

Plain `gh stack submit` opens an editor for PR titles — pass `--auto` from a script or an agent. `gh stack sync` aborts instead of prompting when the local and remote stacks have diverged and there is no tty; that is the safe outcome, not a failure.

- **Fix a lower layer from the top branch; don't switch branches.** `git commit --fixup=<lower-layer-sha>`, then `git rebase --autosquash --update-refs <base>` (no `-i` needed; `--update-refs` moves the layer branches along). Checking out a lower branch to amend it meant a WIP commit, an amend and a rebase per detour — one replayed the old commit and had to be redone with `--onto` — and it switched the tree under review agents and a running suite that were reading it.
- **In a worktree, local `master` is stale.** It is checked out in the main checkout and cannot be fast-forwarded here, so `master...HEAD` in a worktree compares against whatever it was when that checkout last pulled (83 commits behind, once). Use `origin/master` after a `git fetch`, or the lower layer's SHA for a stacked PR.
- **Merge a stack with `gh stack merge --squash --yes [<pr>]`.** It merges every layer up to `<pr>` (default: the whole stack) atomically, on the top's run: GitHub holds each layer to the `master` ruleset, and `.github/workflows/stack-status.yml` posts the top's required checks onto every middle layer whose head is in the tree the top built. No layer needs a run of its own. A layer pushed without the top rebased onto it gets nothing and stays blocked; `gh stack submit` or `gh stack sync`, then the top's run, fixes that. For a top run that finished before the mirror ran, `gh workflow run stack-status.yml -f run_id=<run>`.
- **Merging one layer at a time: bottom-up, and sync after each merge.** Each merge retargets the next layer at `master`, which builds it in full, so only do this when the layers must land separately. GitHub retargets a child PR at `master` on its own when the base merges, but the branch still carries the base's commits — run `gh stack sync` (or `gh stack rebase`) once the base lands so the PR's diff is its own change again. `master` is squash-only, so the base's commits have no counterpart in trunk after the merge: expect that rebase to conflict, and resolve it under the rule below.
- **A red check on a stacked PR is not necessarily its own.** Before debugging, check the bottom of the stack, the only other layer that builds: `gh pr checks <bottom-pr>`. Same job red there → not your bug; say so on your PR and fix it in the base, not in yours. This has already cost real time — a stacked PR reddened on a flake inherited from its base, and the fix for it lived in a third PR entirely.
- **Don't fold a fix for the base into your stack.** It muddies the revert line — the fix disappears if your PR is reverted, and it lands bundled with an unrelated change. Fix the base in the base, or in its own PR.
- **After resolving a stack conflict, diff against the lower branch and re-run the *lower* PR's tests.** For each conflicted file, `git diff <lower-branch> -- <file>` and confirm every remaining difference is deliberately yours. A resolution can compile, pass your tests, and still revert the change below you: git applies an upper-PR copy of a moved code block cleanly *above* the conflict region and marks only the code below, so taking the upper side verbatim silently dropped a lower PR's `sort`/`dedup` and put a `HashSet` seed back into a def hash.
- **A `git rebase --skip` drops the whole commit, not just the redundant part.** A constructor added in the same commit as an unrelated removal vanished when that commit was skipped, and two call sites went back to writing a value the reader rejects. A rebase reports that each commit applied, not that each layer still works. After a skip or a non-trivial conflict, check out every branch in the stack and run its lint and tests.
- **A stack builds its bottom and its top; the middle layers skip.** The `gate` job in `.github/workflows/heph.yml` builds a push, a PR whose base is `master` (the bottom), and a stacked PR that no open PR is based on (the top). Every layer in between is skipped: every check reports "skipped", and the gate's notice and the `Summary` job name the PR stacked on it.
  - **Why: GitHub Actions concurrency is limited on this account.** One CI run is ~29 jobs, more than can run at once, so every extra run queues behind the others and slows every iteration. A `gh stack sync` pushes every layer at once. Building each one would queue one full run per layer for a single change.
  - The top's tree contains every layer below it, so its run tests the whole stack. A stack costs two runs per push, whatever its depth. A failure there is pinned to a layer by reading it, not by building each layer.
  - Merging stays safe: required status checks live in the `master` ruleset, whose condition is `~DEFAULT_BRANCH`, and the gate builds every `master`-targeting PR that does not carry `ci/skip`. A stacked PR merges with skipped checks because nothing is required of it, and its code cannot reach `master` without first becoming a `master`-targeting PR, which builds.
  - The top is worked out when the gate runs, so it can go stale. Opening a new layer on top leaves the old top's run in flight; `gh run cancel` it if the queue matters. Closing the top leaves the layer under it unbuilt until its next push.
- **`ci/force-ci` builds a middle layer anyway. It is almost never the right call.** Each forced layer is another full run in the queue, and its result tells you nothing the top's run doesn't. It does nothing on the top or on a `master`-targeting PR, which build already. Labelling starts the run on its own; removing the label (`unlabeled`) cancels the forced run in flight. On 2026-11-15 two layers of a 3-layer stack (#590 and #592) carried it, and every sync queued a run for each of them, for eleven hours.
- **Editing a PR does not restart CI.** A change of the title, the body or a label makes a run in which every job is skipped. It leaves the run in progress and the PR's checks alone. The exceptions are a change of the base, `ci/skip`, and `ci/force-ci` on a stacked PR.
- **`ci/skip` stops CI on a PR**, whatever its base, and wins over `ci/force-ci`. Adding it cancels the run in progress; removing it starts a full run. A commit that CI has not tested cannot merge into `master` then: its required checks are missing, which blocks it. On the top of a stack it leaves the whole stack untested.
- **Sync after the base merges.** GitHub retargets the child at `master` itself, and that retarget *is* an `edited` event, so it now starts a full run — but the tree it builds still carries the base's commits. `gh stack sync` force-pushes the rebased branch (`synchronize` → another run), and that is the run whose result means anything. You need the rebase regardless, since `master` is squash-only.
- **Don't add a `branches:` filter to `pull_request:`.** It matches the PR's *base*, so stacked PRs got zero runs and an empty check list that reads like a pass (fixed in #240) — invisible, and not overridable by a label. That is why the skip lives in `gate` instead. `tests/root/ci_gate.rs` guards this, plus the rule that every job hangs off `gate`.

## Phases and hand-offs

A change goes through three phases, and **each phase is its own session**:

| Phase | Starts from | Ends with |
|---|---|---|
| Design | the request | a published **spec** |
| Implementation | `/goal implement <spec-url>` | an open PR whose spec tests pass |
| Follow-up | `/goal get PR #<n> green and through review` | a merged PR |

The next session starts from the hand-off's link, never from the conversation that produced it. `/handoff` closes a phase: it brings the spec or the PR description up to date and prints the next session's prompt. If a session has to carry on past a phase boundary, `/compact` there instead of waiting for auto-compact.

**The spec is the contract.** A plan that only describes the change leaves the implementation session to work the details out again, and gives the reviewer nothing to check the code against. The spec has these sections:

- **Goal / Non-goals**: one paragraph each.
- **Invariants and trust**: the rules the change rests on, stated as rules and **confirmed by the user** before any code. Cover every lifetime ("this lock is held for the request / for one use / until exit") and every new cross-component contract ("the provider reports X; who checks it: the engine at runtime, `heph validate`, or nobody?"). Give the alternatives and what each costs. On 2026-10-04, two PRs were half rebuilt because these were never asked. One built a per-revision lock rekey before hearing that locks must not outlive their use. In the other, the spec decided provider labels were "checked on every resolved spec", and the user reversed it after the PR was open: trust the provider and enforce with `heph validate`. A user's "lets do option 1" picks a mechanism. It does not confirm the invariant.
- **Decisions**: each settled decision with its reason. The implementation session does not reopen these.
- **Tests**: each test that defines done, with its layer (unit, `crates/e2e` or `crates/bin-e2e`; see `.claude/testing.md`) and what it proves. Implementation is done when these pass and `lint` exits 0. A test that is dropped or changed is recorded in the PR description.
  - When the spec enumerates cases ("six failure points", "three commands"), Tests maps **each case to a named test** in a table. A case with no row is how a whole stage shipped untested and came back as a review BLOCKER.
  - A heuristic (a parser, a text trimmer, a matcher) gets a table of **adversarial inputs** in Tests before it is written: the near-miss name (`//p:a` vs `//p:ab`), multi-line and empty input, input that went through a wrapper (a memoizer flattens error chains), non-ASCII and control bytes, input over any length cap. One heuristic was rewritten five times as reviewers found these one by one.
- **Accepted exemptions**: every place the change deliberately does *not* hold its own rule (a lock it does not take, a partial result it does write), each with a verdict from each design agent. An exemption written into Files as a side note was waved through at design and became a hermeticity BLOCKER at review.
- **Files**: the files and seams the change touches, and so which board triggers fire.
- **Board**: the verdicts from `/board`, one line per agent and round. A design is not done until it has a design-stage verdict from every agent it triggers. A list of agent names is not a verdict. `/handoff` refuses to close the design phase without them: the label spec above went to implementation unreviewed, although it named its own triggered agents.
- **Open**: the real remaining questions, each marked for the user or for implementation.

The IDs of a spec (`I1`, `D30`, `T4`) stay in the spec and the PR description. Code, comments, test names and `docs/` state the rule itself (`.claude/writing.md`), and `lint` rejects an ID in a comment.

**One implementation context per stack layer.** A stack built and review-fixed in one context grows it past 400k, and every call re-sends all of it: one two-layer session ran 299 calls to a 736k context and 136M input tokens, 67% of it above 150k. Build each layer in its own context — a `general-purpose` agent with `isolation: "worktree"` per layer, continued with `SendMessage` for that layer's review fixes, or end the turn at the layer boundary and `/compact`. The cost is each layer re-reading its own code, which at a small context is a fraction of carrying the other layer.

**A subagent is not a free context.** It cannot `/compact`, so a brief that hands it a whole spec makes it the long session. On 2026-10-19 one implementation agent built an entire redesign in one context, 228 calls to 671k and 91M input, more than every main session of those two days but one. Brief one unit per agent (a stack layer, a PR, a stage of the spec), with a stop condition: commit, report branch, SHA, what is left. Then brief the next unit to a fresh agent.

**Rework goes to a fresh context too.** Two cases count as rework:
- a review-fix round after the first board;
- a redesign the user asks for once code exists.

Brief a fresh agent with the diff range, the finding or the user's words, and the decisions that still hold. Don't do the work in a context that carries the whole history. On 2026-10-04 two sessions made 209 calls above 300k, and both of them were doing this kind of work. One delegated its last fix to a fresh agent and that worked, about 80 calls later than it should have. The gate hook says when context passes 300k.

**An unrelated request is a new session.** Once the PR is pushed, a request that is not about it (another bug, a second small PR) starts a new session. Carried in the old one, it pays for the old one's history on every call.

**Independent changes run in parallel.** One design session can produce several specs. Each gets its own implementation session in its own workspace or worktree, branched off `master`. Stack only when a change can't compile or be reviewed without the one below it (see "Stacked PRs"). Wall-clock time is then the slowest PR, not the sum of all of them.

**Match the model to the job.** Lookups and triage don't need the strongest model: `Explore`, `/ci-triage` (which runs forked on Sonnet), and the `product-vision` and `feature-quality` consults at both stages use `model: "sonnet"`. `code-quality`, `hermeticity` and `compatibility` and the implementation itself inherit the session model.

**Match the effort to the phase, too.** `/effort xhigh` saved during design carries into implementation, and thinking is re-sent on every later call: one implementation session carried ~210k thinking tokens, ~35M input. Use `xhigh` for design and for review agents, `high` (or lower) for implementation, and raise it for the stretch that needs it — concurrency, locking, cache keys. The same goes for the model: a dependency upgrade, its CI fixes and an upstream bug report ran on Fable at `xhigh` for 302 calls (2026-10-18), ~74s of generation per call and six hours of model time against one hour of tools.

**Knowledge goes in the repo, not in memory.** Memory reaches one user's sessions, and only when it happens to be recalled. A trap about this repo belongs in the repo:
- a CI failure signature goes in `/ci-triage`;
- a tooling gotcha goes here or in the doc next to the code;
- a rule that can be checked becomes a test or a hook.

Memory is for the user's preferences.

## Session economy

Every turn re-sends the whole context, so a long session pays for its history on every call — and a turn over 400k tokens is slower as well as dearer. Across ten recent sessions, the four that ran past 300 turns took 92% of the tokens, at a median context of 300–470k; 64% of all input was context beyond the first 150k. The biggest saving is the phase split above.
- **Read narrowly.** `rg -n` to locate, then `sed -n 'A,Bp'` for the range — not `cat` of a whole source file or a whole `docs/*.md`. A 20KB dump is paid again on every later turn. A sweep across many files goes to an `Explore` agent, which returns the conclusion rather than the files.
- **Edit files with Edit/Write, not scripts.** A `python3 - <<EOF … s.replace(…)`, `sed -i` or `perl -pi` edit hides the diff from the user, leaves the harness's view of the file stale (every later touch re-sends it as "changed on disk"), and a heredoc of markdown mentioning `tst` trips the command gate. Several changes are several Edit calls in one message. Bash is for running things. The gate hook refuses these. The prose rule alone was broken 390 times in one session.
  - **One exception: a signature change the compiler verifies.** When adding an argument breaks N call sites and `cargo` lists every one, a `HEPH_SCRIPTED_EDIT=1 sed -i` limited to those `file:line`s is allowed — the compiler is the oracle, not the script. Do it as **one** command over the line numbers cargo printed. A second line-number `sed -i` after an edit that inserted lines hits the wrong lines.
  - Before you write a call site N times, ask whether it needs changing. Often the old signature can stay as a thin wrapper over a new `fn foo_with(.., X)`, and no caller changes. Follow it with `git diff --stat` and `git diff -U0` (so the user sees every change) and a `cargo clippy --keep-going` pass. Propagating one new argument through 48 test sites by hand took 47 Edits and 10.4M input tokens.
- **Send long output to a file.** Redirect build and test output into the scratchpad and grep what you need from the file, instead of letting a whole run into context. Judge the run by its exit code, not by the grep: rustfmt prints `Diff in`, not `error`, and `| tail` hides the status.
- **Don't poll.** CI: `/ci-triage` waits on the run and classifies each failure: a known flake (it reruns it), a failure inherited from a stacked base, or a real break. It reads the failed logs from a file, not into context. The primitive underneath is `gh run watch <run-id> --exit-status` with `run_in_background`. `gh pr checks` right after a push prints "no checks reported", which is not a pass. A local process: `run_in_background`, or Monitor with an until-loop.
- **Artifacts: one publish per round of feedback.** Collect the changes, edit the local file with `Edit`, publish once. Don't read back the published page — the local file is the source.
- **Claude Docs: one `batch` per round, and read narrowly.** Each `update` call takes 1–2 minutes, so one design session spent 17 of its 26 tool minutes on 36 of them. Group a round's edits into one `batch`. Load a `guide` topic once per session; `topic.index` plus `topic.editing` is 46k. Don't `read` a whole node, since one read returned 119k. Export the doc to the scratchpad and `rg` it, then read the section you need.
- **The shell is zsh with GNU coreutils from nix**, not bash or BSD: `stat -c` (not `-f`), no `mapfile`, `sed -i` takes no suffix argument. A directory under `~/.claude/projects/` starts with `-`, so it needs `--` or `./` before it reaches `ls`/`du`/`find`.

## Review Board

Standing agents (`.claude/agents/`) own quality for this project. They are advisory — they return verdicts, you implement.

### Always consult

For any non-trivial feature or change. Skip for typo fixes, comment edits, and mechanical renames.

| Agent | Owns | Consult at |
|---|---|---|
| `product-vision` | Is it the right thing; fast/easy/useful for humans *and* agents; CLI surface, naming, **diagnosability** ("why did it do that?" is a design-time requirement) | **Design** (before writing code), and again on the finished UX |
| `feature-quality` | Test coverage, corner cases, and the low-overhead promise (memory, disk, CPU, allocations, per-target cost) | **Design** (what will this cost?) and **review** (is it tested, is it cheap?) |
| `code-quality` | Correctness, soundness, Rust idiom, code smells, wheel-reinvention | **Review**, before commit |

### Consult when triggered

Mechanical triggers — if the change touches it, consult. Not a judgment call.

| Agent | Trigger | Consult at |
|---|---|---|
| `hermeticity` | New/changed `Driver` or `Provider`; anything feeding the input hash, def hash, or cache key; sandbox input/output declaration | **Design** and **review** |
| `compatibility` | `proto/`; `crates/plugin-abi`, `heph_plugin.h` or a protocol number; cache serialization / on-disk or remote-cache format; Starlark builtins or rule signatures; CLI command/flag/exit-code/`--json` shape | **Design** (before the format is fixed) and **review** |
| `perf-measurement` | Change lands on a hot path (result/spec resolution, hashing, cache read, provider walk); a perf claim needs proof; something feels slower | **After** implementation, before commit |

### Rules

- Consults at the same stage run in parallel — one message, multiple agents.
- **`/board design` and `/board review` run a consult.** The skill works out the triggered agents from the files touched, writes one brief, runs the consults in parallel, and records the verdicts in the spec's Board section.
- **Brief the agent; don't send it to rediscover the change.** Give it the diff range or artifact link, the specific question, and the files that matter. An agent told only "review this" re-reads the codebase from scratch: one design session spent 124M tokens on 36 consults, nearly twice its own 67M. Consult the always-consult three plus only the agents whose trigger fired. For a follow-up round, continue the same agent with `SendMessage` rather than spawning a fresh one.
- A **BLOCKER** from `feature-quality`, `code-quality`, `hermeticity`, or `compatibility` is fixed, or explicitly overruled with a stated reason, before the commit.
- **NOT HERMETIC** and **BREAKING** are never silently accepted — either fix, or record the decision in the commit body.
- A **RETHINK** / **DON'T BUILD** from `product-vision` goes back to the user, not around them.
- **Per-platform behavior is the user's decision.** The supported set is `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin` — no BSD, no Windows, no 32-bit — and features work uniformly across all three by default, on the OS axis (Linux vs macOS) and the arch axis (x86_64 vs aarch64) alike. A divergence may be the right answer — but it is never settled by an agent or by the implementation. Flag it (what differs, on which target, what each option costs) and put the call to the user before writing the code. CI lints all three supported targets (darwin from Linux) and runs the tests of every crate with platform-conditional code on each of them, so a green CI covers an arch-conditional change in the crate that owns it — but the full suite runs on linux/amd64 only, behavior reached only through a third-party dependency is tested only there, and the `linux/arm64` *release* binary is cross-compiled while its test job builds natively, so a toolchain-specific break there is still uncovered.
- **Adding a dependency is allowed** when it gets the job done reliably. A maintained crate beats a fragile hand-rolled version. What still gets flagged: duplicating a crate already in the tree, a second copy of an ecosystem (async runtime, TLS, HTTP client, allocator), hot-path or startup cost, and support limited to one OS or one arch. Adding a dependency also re-resolves the **whole** lockfile.
  - Once, adding 40 crates bumped tokio and 200 other packages, and it broke an unrelated engine test on macOS only. It looked like a flake.
  - Check `git diff master -- Cargo.lock | grep -c '^-version'`. If existing pins moved, run `git checkout master -- Cargo.lock && cargo check --workspace` so that only what the new crates need changes.

@.claude/writing.md
@.claude/rust.md
@.claude/testing.md
@.claude/architecture.md