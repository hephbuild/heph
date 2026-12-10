{ pkgs, lib, config, inputs, ... }:

let
  # Go's own nixpkgs (see `go` under `packages`). The exact patch is asserted,
  # not just the minor: Go 1.27.2 changed the export data format, and
  # heph-govet must be built with a Go at least as new as the one that compiled
  # what it reads. `devenv update nixpkgs-go` that moves Go fails here until the
  # pins below move with it.
  goPkgs = import inputs.nixpkgs-go { system = pkgs.stdenv.system; };
  go =
    assert lib.assertMsg (goPkgs.go_1_27.version == "1.27.4")
      "nixpkgs-go has go ${goPkgs.go_1_27.version}, but heph pins 1.27.4: move DEFAULT_GO_VERSION (crates/plugin-go/src/plugingo/toolchain.rs), the hermetic checksums in crates/plugingo-e2e/tests/common/mod.rs and the repo's go.mod files with it";
    goPkgs.go_1_27;

  # kache — the `RUSTC_WRAPPER` (see `env.RUSTC_WRAPPER` below). Not in nixpkgs,
  # and the upstream flake builds it from source against a pinned toolchain,
  # which would land in the devenv shell's critical path on every cold CI
  # runner. The published release binaries are self-contained (static musl on
  # Linux, signed Mach-O on darwin), so fetch those instead: ~2s and no compile.
  #
  # Bumping: change `version`, then re-derive each `hash` — upstream publishes a
  # `<asset>.sha256` next to every asset, and
  #   nix hash convert --hash-algo sha256 --to sri <hex>
  # turns that hex into the SRI form below. All four are verified by Nix at
  # fetch time, so a wrong hash fails loudly rather than silently installing
  # something else.
  #
  # A bump that changes kache's cache key format also wants a new R2 prefix
  # (`.github/actions/setup-nix`), so the old entries age out instead of
  # sitting next to ones nothing can hit. The release notes say when it moves
  # ("Cache keys move from version N to M"); 2.2.0 is key version 35.
  kacheVersion = "2.2.0";
  kacheAssets = {
    aarch64-darwin = {
      target = "aarch64-apple-darwin";
      hash = "sha256-gJZJLch4eW22p5/vBfPhWsivRQBZxZ2x9UbuwA2Bw/U=";
    };
    x86_64-darwin = {
      target = "x86_64-apple-darwin";
      hash = "sha256-y3bv1cIwI7/yfLK314exObGP0MhR3ahPRbX3ESjDiw4=";
    };
    x86_64-linux = {
      target = "x86_64-unknown-linux-musl";
      hash = "sha256-7rbnK59V0OnWHK4Hif+o86uMM77xZrevZVzAgGRH66w=";
    };
    aarch64-linux = {
      target = "aarch64-unknown-linux-musl";
      hash = "sha256-mcdOkzKpLo8G1vvbB3r/U2XzZNW15tac8BP6YW6IfyI=";
    };
  };
  kacheAsset =
    kacheAssets.${pkgs.stdenv.hostPlatform.system}
      or (throw "kache: no prebuilt binary for ${pkgs.stdenv.hostPlatform.system}");
  kache = pkgs.stdenvNoCC.mkDerivation {
    pname = "kache";
    version = kacheVersion;
    src = pkgs.fetchurl {
      url = "https://github.com/kunobi-ninja/kache/releases/download/v${kacheVersion}/kache-${kacheAsset.target}.tar.gz";
      inherit (kacheAsset) hash;
    };
    # Files at the tarball's root, no directory to strip: `kache` (the client
    # every compile runs), `kache-engine` (the daemon and the client's local
    # fallback), and the `kache-cl`/`kache-clang-cl` C launchers. Since 2.0 the
    # client and engine are a pair: they must come from the same release and
    # sit in the same directory, where the client looks for the engine.
    sourceRoot = ".";
    dontBuild = true;
    # Static musl / already-signed Mach-O. patchelf would only break the former
    # (there is no interpreter to rewrite) and invalidate the latter's signature.
    dontPatchELF = true;
    dontStrip = true;
    # `kache-rustc` is the name `RUSTC_WRAPPER` uses — see there for why. The C
    # launchers are left out: C is not cached here, on purpose (same place).
    installPhase = ''
      install -Dm755 kache $out/bin/kache
      install -Dm755 kache-engine $out/bin/kache-engine
      ln -s kache $out/bin/kache-rustc
    '';
  };

  # cargo-zigbuild — the cross-linking driver behind both Linux release builds
  # (see the zigbuild comment in `.github/workflows/heph.yml`). rustc 1.99
  # passes `-Wl,--fix-cortex-a53-843419` to the linker for
  # aarch64-unknown-linux-gnu; cargo-zigbuild < 0.23 forwards it to zig as is,
  # zig rejects it ("unsupported linker arg"), and the linux/arm64 cross build
  # dies at link. 0.23 strips it. nixpkgs' cargo-zigbuild trails upstream (the
  # rolling input ships 0.23.4 while this pins 0.24.1, whose fixes for zig 0.17
  # — no `-Wl,-O1`, response-file quoting — the cross build wants), so take the
  # published release binary the same way as kache, and the version moves only
  # here: static musl on Linux, Mach-O on darwin. Unlike
  # kache's, the tarball has a `cargo-zigbuild-<target>/` directory at the
  # root, which the default unpack enters, so no `sourceRoot` here.
  #
  # Only the systems that run it get the prebuilt: x86_64-linux (CI
  # cross-compiles both Linux targets on the amd64 runner) and aarch64-darwin
  # (the local shell). Upstream ships no static musl aarch64-linux asset (only
  # a glibc one), and that system never cross-compiles, so it — and anything
  # else — keeps nixpkgs' package.
  # Bumping: as for kache above (`<asset>.sha256` next to each release asset,
  # `nix hash convert` to SRI).
  cargoZigbuildVersion = "0.24.1";
  cargoZigbuildAssets = {
    aarch64-darwin = {
      target = "aarch64-apple-darwin";
      hash = "sha256-440qMKqPTCe/njztJmquH0fk29a+k5hS7AfYZi7sQI4=";
    };
    x86_64-linux = {
      target = "x86_64-unknown-linux-musl";
      hash = "sha256-8JsYClF68OTdS//JIbuI5atwVFKp3ZSMYeSJswIMaMI=";
    };
  };
  cargoZigbuildPrebuilt = asset: pkgs.stdenvNoCC.mkDerivation {
    pname = "cargo-zigbuild";
    version = cargoZigbuildVersion;
    src = pkgs.fetchurl {
      url = "https://github.com/rust-cross/cargo-zigbuild/releases/download/v${cargoZigbuildVersion}/cargo-zigbuild-${asset.target}.tar.xz";
      inherit (asset) hash;
    };
    dontBuild = true;
    # Same reasoning as kache: static musl has no interpreter to rewrite, and
    # stripping the Mach-O would invalidate its signature.
    dontPatchELF = true;
    dontStrip = true;
    installPhase = "install -Dm755 cargo-zigbuild $out/bin/cargo-zigbuild";
  };
  cargoZigbuild =
    let asset = cargoZigbuildAssets.${pkgs.stdenv.hostPlatform.system} or null;
    in if asset == null then pkgs.cargo-zigbuild else cargoZigbuildPrebuilt asset;

  # buffa — the protobuf codegen behind `gen` (see `buf.gen.yaml`). It replaced
  # prost, which cannot read an editions file (`unknown syntax: editions`). Not
  # in nixpkgs; the release binaries are self-contained (static-pie on Linux,
  # libSystem-only Mach-O on darwin), so fetch them the same way as kache.
  #
  # Bumping: change `buffaVersion` to match the exact `buffa` pin in the root
  # `Cargo.toml`'s `[workspace.dependencies]` (generated code and runtime are
  # released together, and the generated code uses `buffa::__private`),
  # then re-derive each hash from the release's `checksums-sha256.txt` with
  #   nix hash convert --hash-algo sha256 --to sri <hex>
  buffaVersion = "0.9.2";
  buffaAssets = {
    aarch64-darwin = {
      os = "darwin-aarch64";
      gen = "sha256-ZU9KXVghKvvbPex0ddmda8bLosEIB8N1FlLNOAbPWl0=";
      packaging = "sha256-fyIT67PeYDYbXvnJGqduCS9hxwvZsMtjEwL+z2d/eOw=";
    };
    x86_64-linux = {
      os = "linux-x86_64";
      gen = "sha256-6Nh7DMNL61Ukg1iI2mlJAd7uzK79g0/VwDMAN1tilog=";
      packaging = "sha256-ll5bey72hH9ll9MlZUaKCT1wq4LudMMm/1OXsE1BkWE=";
    };
    aarch64-linux = {
      os = "linux-aarch64";
      gen = "sha256-FPgoXMVY8TaqqKQB6ALw6eemVehtv4Xe14QfNf32K0I=";
      packaging = "sha256-N6UancnWLbYHDyAvEumgvZqL83z6Stv+tgPPq+D5/1g=";
    };
  };
  buffaAsset =
    buffaAssets.${pkgs.stdenv.hostPlatform.system}
      or (throw "buffa: no prebuilt plugin for ${pkgs.stdenv.hostPlatform.system}");
  buffaPlugin = name: hash: pkgs.stdenvNoCC.mkDerivation {
    pname = name;
    version = buffaVersion;
    src = pkgs.fetchurl {
      url = "https://github.com/anthropics/buffa/releases/download/v${buffaVersion}/${name}-v${buffaVersion}-${buffaAsset.os}";
      inherit hash;
    };
    dontUnpack = true;
    dontBuild = true;
    dontPatchELF = true;
    dontStrip = true;
    installPhase = "install -Dm755 $src $out/bin/${name}";
  };

  binLocation = "$HOME/.local/bin/heph3";
  qualityCrates = "-p heph -p e2e -p bin-e2e -p testkit -p plugingo-e2e -p htspec-derive -p core -p config -p coreutils -p template -p sqlite -p walk -p proc -p execrunner -p model -p attach -p sandboxfuse -p plugin -p plugin-abi -p plugin-sdk -p plugin-stabby -p plugin-go-cdylib -p builtins -p plugin-buildfile -p driver-support -p driver-bridge -p plugin-exec -p plugin-nix -p plugin-devenv -p plugin-devenv-cdylib -p plugin-http -p plugin-oci -p plugin-query -p plugin-go -p plugin-gh -p plugin-gh-cdylib -p archive -p plugin-archive -p plugin-oci-cdylib -p plugin-entrypoint-test-cdylib -p telemetry -p tui -p lock -p fetch -p selfupdate -p engine -p xstarlark-fmt -p bench-corpus -p bench -p output -p output-derive";
in
{
  # https://devenv.sh/basics/

  # https://devenv.sh/packages/
  packages = [
    pkgs.git
    # `commands::tool::completions`' test runs heph's zsh completion script
    # under a real zsh; CI's Linux runners have none of their own.
    pkgs.zsh
    # The Go toolchain the go-plugin tests build against. Everything that calls
    # `require_go!` runs `go` from PATH (`gotool = "host"`), so without this the
    # whole suite depends on whatever the machine happens to have — and CI's
    # macOS runner has none, which silently skipped every Go test there: 463
    # `plugin-go` unit tests finished in 0.55s instead of 62s, and all 33
    # `plugingo-e2e` tests in 0.25s instead of ~10min. Pinning it here fixes
    # that for CI and local runs at once, and `gen-go-large` gets a `go` too.
    #
    # A `gotool = "<version>"` workspace downloads its own hermetic SDK and is
    # unaffected by this; only the `host` toolchain reads it.
    #
    # Pinned to exactly 1.27.4, the same as `DEFAULT_GO_VERSION` and the repo's
    # own go.mod files, from its own input (`nixpkgs-go` in devenv.yaml): the
    # shell's nixpkgs had no 1.27, and bumping it re-resolves everything else.
    # `GOTOOLCHAIN=local` below makes a go.mod that needs a newer Go fail
    # instead of downloading one.
    go
    # delve, for the go plugin's debug families. heph ships none (the `dlv`
    # option names a target the workspace provides); the plugingo-e2e debug
    # tests use this one through `//@heph/bin:dlv`, rather than building delve
    # from source, a cold build of minutes on a CI runner. It must support the
    # Go above: this nixpkgs has 1.27.2, the release for Go 1.27.
    pkgs.delve
    # The build legs compress every release asset (`<asset>.zst`, see
    # "Compress release assets" in heph.yml); pinned here rather than relying
    # on whatever the runner image ships.
    pkgs.zstd
    pkgs.buf
    (buffaPlugin "protoc-gen-buffa" buffaAsset.gen)
    (buffaPlugin "protoc-gen-buffa-packaging" buffaAsset.packaging)
    pkgs.zig
    # 0.24.1 prebuilt where the cross build runs; see `cargoZigbuild` above.
    cargoZigbuild
    pkgs.tokio-console
    kache
    # The test runner behind `tst` and CI. It schedules every test binary at
    # once instead of one after another, runs each test in its own process,
    # turns a hang into a named TIMEOUT (`.config/nextest.toml`), and provides
    # the `archive` / `--partition slice:` that shard `plugingo-e2e` in CI.
    pkgs.cargo-nextest
    # `rust-objcopy`/`rust-strip` (wraps the `llvm-tools` component's
    # llvm-objcopy, below) — used by `scripts/patch-slot.sh`'s CI caller to
    # derive the "std" release flavour's stripped binary. LLVM-based and
    # target-agnostic, unlike host binutils `strip`: the Linux arm64 leg
    # cross-compiles on an amd64 runner (see the zigbuild comment in
    # `.github/workflows/heph.yml`), and a native `strip` typically can't
    # touch a foreign-arch ELF. (`zig objcopy` was tried first — it's already
    # in this shell for zigbuild — but its `--strip-all` hits unimplemented
    # code paths on real release-profile output; cargo-binutils' llvm-objcopy
    # is the mature tool for this.)
    pkgs.cargo-binutils
    # `scripts/patch-slot.sh` stamps the version/flavour slots with it. Pinned
    # here rather than taken from the host: CI ran it on whatever python the
    # runner image happened to ship, and the local `e2e` path now runs the same
    # patch (see `scripts.e2e`), where a machine without an interpreter — a Mac
    # with no Xcode CLT, say — would otherwise fail to stage artifacts at all.
    pkgs.python3
    # pkg-config + libfuse for the `fuse-sandbox` feature.
    # - Linux: `fuse3` ships headers/pc files fuser links against.
    # - macOS: `macfuse-stubs` provides the build-time `osxfuse.pc` per
    #   fuser's README (https://github.com/cberner/fuser). The kext
    #   itself still needs the macFUSE installer at runtime.
    pkgs.pkg-config
  ] ++ lib.optionals pkgs.stdenv.isDarwin [
    pkgs.samply
    pkgs.macfuse-stubs
    # The darwin linker, `-fuse-ld=heph` (`.cargo/config.toml` explains why
    # ld64 is not used). Xcode's ld-prime when the machine has one, since it
    # links in half lld's time; nix's lld otherwise. ld-prime is not open
    # source, so nix cannot pin it. `enterShell` picks which one.
    pkgs.lld
    (pkgs.writeShellScriptBin "ld64.heph" ''
      exec "''${HEPH_DARWIN_LD:-ld64.lld}" "$@"
    '')
  ] ++ lib.optionals pkgs.stdenv.isLinux [
    pkgs.fuse3
    # The aarch64-linux dev linker (`.cargo/config.toml` names it for
    # `aarch64-unknown-linux-gnu`). rustc links x86_64 Linux with its bundled
    # lld already; aarch64 still goes through the C compiler's GNU ld, which
    # made the linux/arm64 test job's links about twice as slow. `-B` points
    # the compiler driver at nix's `ld.lld` rather than whatever is on PATH.
    # Release builds never see it: zigbuild sets the target's linker in the
    # environment, which wins over the config file.
    pkgs.lld
    (pkgs.writeShellScriptBin "heph-aarch64-linux-cc" ''
      exec cc -fuse-ld=lld -B${pkgs.lld}/bin "$@"
    '')
  ];

  # Route every rustc invocation through kache (local + CI, since CI runs inside
  # this shell). Replaced sccache, which cannot cache "crates that invoke the
  # system linker" — i.e. `bin`, `dylib`, `cdylib` and `proc-macro`. That is
  # exactly this workspace's expensive tail: the `heph` binary, the three plugin
  # cdylibs, every proc-macro, and every test harness. kache caches all of them.
  #
  # Named `kache-rustc`, a symlink to `kache`, so that only rustc goes through
  # it. The `cc` crate takes `RUSTC_WRAPPER` as its C compiler wrapper as well
  # when its file stem is a wrapper it knows (`kache` is one), and build
  # scripts' C (aws-lc-sys, zstd-sys, onig_sys: ~490 objects) would then be
  # cached too. Measured on CI, that is a loss: each object is ~1s to fetch from
  # R2 against ~0.1s to compile, the fetches barely overlap, and they queue
  # ahead of the Rust hits for the daemon's download slots. A warm run went from
  # 30 to 37 minutes. kache only cares that argv[0] is not a compiler name.
  #
  # No remote is configured here, so a local shell is a local-disk cache. Since
  # kache 2 the daemon (`kache-engine daemon run`) coordinates local compiles
  # too: the first rustc through the wrapper starts one for the store if none
  # is running — even cargo's `rustc -vV` probe, so `cargo tree` will do — and
  # it outlives the shell (idle shutdown is off by default) until
  # `kache daemon stop`. It is not required: a compile that cannot reach it
  # falls back to a local engine on the same store. CI points the same wrapper at R2
  # through a kache config file (see `.github/actions/setup-nix`). To share
  # CI's cache locally, write the same `[cache.remote]` table, export
  # `KACHE_S3_ACCESS_KEY` / `KACHE_S3_SECRET_KEY`, and run
  # `kache daemon restart` — the daemon owns every remote lookup and upload,
  # and one already running keeps the environment it started with.
  env.RUSTC_WRAPPER = "kache-rustc";

  # Use the shell's Go, always. With the default (`auto`), a go.mod that asks for
  # a newer Go silently downloads that toolchain into the module cache — so the
  # Go a build ran with depended on the network and on which module it was in.
  env.GOTOOLCHAIN = "local";

  # Cache linked `bin` and `--test` executables on macOS too, not just Linux.
  #
  # kache 1.x and 2.x default this on everywhere; it is set explicitly because kache
  # 0.x defaulted it off for macOS, and the reason to want it on there is not
  # obvious. A Mach-O binary carries
  # only a *debug map* (`N_OSO` entries naming each `.o` by path + mtime) rather
  # than embedded DWARF, so a restored mac binary points at object files that no
  # longer match and LLDB drops to function names without file:line. Linux
  # embeds DWARF in the binary and restores losslessly.
  #
  # Turned on anyway, uniformly, because the release artifacts already have no
  # file:line on macOS to lose: cargo overrides rustc's macOS default to
  # `split-debuginfo = "unpacked"` for any profile with debug info (including
  # `[profile.release]`, which sets `debug = "line-tables-only"`), so the shipped
  # mac binary references `.o` files left behind on a CI runner. Fixing that
  # needs a `.dSYM` shipped as a release asset — tracked separately, not here.
  # The only live cost is attaching a debugger to a locally cache-restored mac
  # binary; touch the crate and rebuild to get a freshly linked one.
  env.KACHE_CACHE_EXECUTABLES = "1";

  # https://devenv.sh/languages/
   languages.rust = {
     enable = true;
     channel = "stable";
     # `llvm-tools`: ships llvm-objcopy/llvm-strip in the sysroot, which
     # `cargo-binutils` (above) wraps as `rust-objcopy`/`rust-strip`.
     components = [ "rustc" "cargo" "clippy" "rustfmt" "rust-analyzer" "llvm-tools" ];
     targets = [ "x86_64-apple-darwin" "aarch64-apple-darwin" ]
       ++ lib.optionals pkgs.stdenv.isLinux [ "x86_64-unknown-linux-gnu" "aarch64-unknown-linux-gnu" ];
     # devenv defaults this on for Linux (since 2026-10-22). Keep it off; it
     # breaks every link and fights the linkers `.cargo/config.toml` picks:
     # - It exports NIX_LD_USE_RESPONSE_FILE=1 shell-wide. rust-overlay's
     #   `gcc-ld/ld.lld` is nixpkgs's ld-wrapper.sh with `@mktemp@`/`@rm@`
     #   left unsubstituted, and that variable is what steers it into the
     #   branch using them: "ld.lld: line 280: @mktemp@: command not found".
     # - It sets CARGO_TARGET_<host>_LINKER, which overrides the linker that
     #   `.cargo/config.toml` names for aarch64 Linux.
     clangLinker.enable = false;
   };

  # https://devenv.sh/processes/
  # processes.dev.exec = "${lib.getExe pkgs.watchexec} -n -- ls -la";

  # https://devenv.sh/services/
  # services.postgres.enable = true;

  # https://devenv.sh/scripts/
  # `gen` and `gen-proto` work on the checkout they are run from — the cargo
  # workspace around `$PWD`, as `target-dir .` resolves it — not on
  # `$DEVENV_ROOT`, which is wherever the shell was started. An agent in a
  # second worktree runs them from a shell started in the main checkout:
  # anchored at `$DEVENV_ROOT`, `gen` deleted and regenerated the main
  # checkout's `gen/` under whatever was building there, and the worktree
  # still had none. A workspace without heph's `buf.gen.yaml` and
  # `proto/Cargo.toml.tpl` is refused rather than having its `gen/` removed.
  # `tests/root/gen_script.rs` runs this text.
  scripts.gen-proto.exec = ''
    set -euo pipefail
    root="$(cargo locate-project --workspace --message-format plain)"
    cd "''${root%/Cargo.toml}"
    buf generate
  '';
  scripts.gen.exec = ''
    set -euo pipefail
    root="$(cargo locate-project --workspace --message-format plain)"
    root="''${root%/Cargo.toml}"
    if [ ! -f "$root/buf.gen.yaml" ] || [ ! -f "$root/proto/Cargo.toml.tpl" ]; then
      echo "gen: $root is not a heph checkout (no buf.gen.yaml or proto/Cargo.toml.tpl); run gen from inside one" >&2
      exit 1
    fi
    echo "gen: regenerating $root/gen" >&2
    rm -rf "$root/gen"
    (cd "$root" && gen-proto)
    cp "$root/proto/Cargo.toml.tpl" "$root/gen/proto/Cargo.toml"
  '';
  scripts.gen-go-large.exec = ''
    rm -rf $DEVENV_ROOT/example/go/large
    cd $DEVENV_ROOT/tools/gorepogen
    go run . -seed 42 -out $DEVENV_ROOT/example/go/large -module example.com/large -pkgs 500 -max-depth 7
    cd $DEVENV_ROOT/example/go/large && go mod tidy
  '';
  # Set up the example workspace end to end: regenerate the large go repo and
  # install the go plugin (cdylib + manifest) into ~/.heph/plugins/go via
  # `install-go-plugin`. example/.hephconfig2 loads it in-process behind the
  # stable ABI via `path: ~/.heph/plugins/go/heph-go-plugin.json` (native speed —
  # see ai-docs/PERFORMANCE.md).
  scripts.gen-example.exec = ''
    gen
    gen-go-large
    install-go-plugin
    # The example workspace's `execrunner` package needs both: a
    # `devenv.runner` for the build environment and an `oci.runner` for the
    # runtime one. Neither is compiled into the CLI.
    install-devenv-plugin
    install-oci-plugin
  '';
  # Four clippy passes — default features, `--all-features`,
  # `--no-default-features`, and the release shape (`--lib --bins`, below) —
  # then fmt-check all hand-written crates
  # (qualityCrates; generated gen/proto is excluded). What each pass is actually
  # worth is measured below rather than assumed from its name: the
  # `--all-features` one covers almost nothing here, and the
  # `--no-default-features` one only works with the exclusions it carries.
  #
  # `--workspace --all-targets` is load-bearing. Do NOT shorten it. Both flags
  # were verified by injecting a deliberate error and re-running, not assumed
  # from the flag name:
  #
  #   - Without `--workspace`: the repo root is itself a package (`heph`), so
  #     cargo's default selection is that package and *its dependency graph*.
  #     Two things fall outside it. Every member that the root binary does not
  #     depend on is never compiled at all — `plugin-go`, `plugin-gh`, the
  #     cdylibs, `plugin-abi`/`sdk`/`stabby`, `testkit`, and the `e2e` crates.
  #     And no member's **test** targets are built, in the graph or out. (A
  #     member lib that *is* in the graph does get linted, because cargo passes
  #     that package's `[lints]` to rustc regardless of primary status — so the
  #     hole is "not compiled" and "tests not compiled", not "compiled without
  #     lints".)
  #   - Without `--all-targets`: `#[cfg(test)]` modules, `tests/`, `benches/`
  #     and `examples/` are skipped. Most of this repo's test code lives in
  #     `#[cfg(test)] mod tests` inside member crates.
  #   - Without `--workspace` the `--all-features` pass was a 0.30s no-op: the
  #     root package's sole feature (`fuse-sandbox`) is already default, and the
  #     feature-gated code it promises to cover lives in members that were not
  #     selected. Measured honestly, it is *still* close to a no-op with
  #     `--workspace` (2.31s, zero units recompiled after the default pass):
  #     only four members declare features, and `--workspace` already unifies
  #     every one of them on — the cdylibs pull `plugin-sdk/stabby` →
  #     `plugin-stabby/host` → `plugin-abi`, and the root's default pulls
  #     `sandboxfuse/fuse-sandbox`. It is kept as cheap insurance against a
  #     future feature nothing else references, not because it covers anything
  #     today. The pass that does add coverage is `--no-default-features`.
  #
  # Together those hid 323 clippy errors, and let the gate pass on a tree that
  # did not compile: a trait impl missing a method inside `crates/engine`'s
  # `mod tests` is invisible to a run that never builds that target, so `Lint`
  # went green while every `Test` job went red on the same commit.
  #
  # A bare `cargo clippy` here is green while CI is red, and vice versa. If you
  # want a faster local loop, narrow with `-p <crate>` — never by dropping
  # `--workspace`.
  #
  # `tests/root/lint_gate.rs` asserts these flags are still here, and that every
  # workspace member inherits `[workspace.lints]` — a member that does not is
  # linted with stock clippy only, which is the same silent hole one level down.
  #
  # The third pass covers `fuse-sandbox` **off**, and its selection is the
  # subtle one. `--workspace --no-default-features` looks like it turns the
  # feature off and does not: `crates/e2e`, `crates/plugingo-e2e` and
  # `crates/testkit` depend on the root `heph` package with default features on,
  # and cargo unifies features across the whole selection, so that edge switches
  # `fuse-sandbox` straight back on. Verified, not reasoned: with an
  # `indexing_slicing` error injected into `crates/sandboxfuse/src/stub.rs` — the
  # file that is compiled *only* when the feature is off — the naive invocation
  # exits 0 and the excluded one exits 101.
  #
  # Because that is invisible when it regresses (a new member with
  # `heph = { path = ".." }` silently re-enables it, and the pass keeps
  # reporting green while linting the wrong arm), the script *asserts* the
  # feature is off before linting rather than trusting the flag. `cargo tree -i`
  # exits non-zero when the package is absent from the resolved graph, which is
  # the state we want.
  #
  # The fourth pass lints what the release build compiles: every member's lib
  # and bins, no test target, so no dev-dependency feature is on. The three
  # `--all-targets` passes cannot see that shape. A crate's tests turn on its
  # dev-dependencies' features — `plugin-buildfile` dev-depends on itself with
  # `test-support`, which gates a `pub use` re-export — so a function reached
  # only through such a re-export is used in every one of them and dead in
  # `cargo build --release`. CI's Build and Go E2E build jobs warned
  # `function run is never used` while `lint` was green. Verified, not
  # reasoned: with `serve_stdio` calling `server::run` directly (so
  # `lsp::run` is reached only through the `test-support` re-export), the
  # three passes above exit 0 and this one exits 101 on `dead-code`.
  #
  # It is also the pass that reports `[workspace.lints.cargo]`'s
  # `unused_dependencies`. cargo judges "unused" against the targets being
  # built, and only for selected packages: a `[dependencies]` entry only the
  # tests use is used under `--all-targets`, and a member compiled as a mere
  # dependency of the selection is not checked at all. Measured: with `enclose`
  # back in `crates/core`'s `[dependencies]`, `--workspace --all-targets` exits
  # 0, the release build's own selection (`--bin heph --lib -p heph -p <the
  # cdylibs>`) exits 0, and `--workspace --lib --bins` exits 101. Hence
  # `--workspace`, a superset of what the Build job compiles, rather than its
  # exact `-p` list.
  #
  # It needs the per-selection resolve, like the feature-off pass (it runs after
  # the `unset`): CI's Build job has no workspace-wide unification. And
  # `--workspace` carries the fuse-sandbox trap one feature over: a member whose
  # *normal* dependencies turn on a `test-support` feature would turn it on for
  # the whole selection, and the pass would go back to linting the test shape
  # while the Build job does not. So the script asserts no `test-support`
  # feature is resolved without dev edges, with a positive control that one is
  # resolved with them.
  #
  # Remaining gaps, so nobody has to rediscover them:
  #   - `--all-targets` does not include doctests (10 blocks).
  #   - `cargo test --no-default-features` is not run — the feature-off arm is
  #     compiled and linted, never executed. `crates/sandboxfuse`'s
  #     `fuse_sandbox_is_a_default_feature` asserts the feature *is* on, so a
  #     test leg would need that test `#[cfg]`-split first.
  #   - CI lints all three supported platforms: `linux/amd64` in its own Lint
  #     job, `darwin/arm64` and `linux/arm64` as the first step of their Test
  #     legs. Both axes are covered, so an `#[expect(clippy::…)]` that is
  #     unfulfilled only on `aarch64-unknown-linux-gnu` is caught there.
  #
  # The flags are written out literally in both scripts rather than factored
  # into a shared Nix variable on purpose: `tests/root/lint_gate.rs` guards them by
  # reading this file, and a guard that reads back an interpolation hole rather
  # than the flags guards nothing.
  scripts.lint.exec = ''
    set -euo pipefail
    echo '> clippy'
    cargo clippy --workspace --all-targets --locked -- -D warnings
    echo '> clippy --all-features'
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
    # Assert the feature is genuinely off before linting it. A *successful*
    # `cargo tree -i fuser` means `fuser` is still in the resolved graph, i.e.
    # the pass below would lint the fuse-sandbox=on arm while announcing the
    # opposite. Absence is specifically "did not match any packages" — matching
    # on the exit code alone would read *any* cargo failure (an ambiguous
    # `fuser` after a transitive version bump, a resolver error) as "feature
    # off" and wave the wrong arm through, which is the silent-green failure
    # this whole gate exists to remove.
    #
    # The feature-off arm needs cargo's per-selection resolve: a local shell
    # resolves features for the whole workspace (see `enterShell`), so the
    # excluded members' default features would turn fuse-sandbox back on.
    unset __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS CARGO_UNSTABLE_FEATURE_UNIFICATION CARGO_RESOLVER_FEATURE_UNIFICATION
    echo '> checking --no-default-features really disables fuse-sandbox'
    if fuser_tree=$(cargo tree --workspace --exclude e2e --exclude plugingo-e2e --exclude testkit --exclude bench --no-default-features --locked -i fuser 2>&1); then
      echo "error: --no-default-features left 'fuser' in the dependency graph, so the pass below would lint the fuse-sandbox=on arm and the feature-off code is still covered by nothing." >&2
      echo "       Some selected package pulls the root 'heph' package (or 'sandboxfuse') with default features on; exclude it here and in 'fix'." >&2
      printf '%s\n' "$fuser_tree" >&2
      exit 1
    elif ! printf '%s' "$fuser_tree" | grep -q 'did not match any packages'; then
      echo "error: cargo tree failed for a reason other than 'fuser' being absent, so this check proved nothing:" >&2
      printf '%s\n' "$fuser_tree" >&2
      exit 1
    fi
    # Positive control. Without it, `fuser` leaving the graph for an unrelated
    # reason — renamed, or the FUSE backend swapped — makes the check above pass
    # forever while proving nothing, because "absent when off" and "absent
    # always" look identical from one direction.
    if ! cargo tree --workspace --locked -i fuser >/dev/null 2>&1; then
      echo "error: 'fuser' is not in the graph even with fuse-sandbox on, so the check above cannot tell 'feature off' from 'package gone'. Point this probe at whatever the feature now pulls in." >&2
      exit 1
    fi
    echo '> clippy --no-default-features'
    cargo clippy --workspace --exclude e2e --exclude plugingo-e2e --exclude testkit --exclude bench --all-targets --no-default-features --locked -- -D warnings
    # The release pass must not resolve any dev-only feature, or it lints the
    # test shape again. A here-string, not `printf | grep -q`: grep exits at the
    # first match, and under `pipefail` the writer's SIGPIPE would fail the
    # pipeline and read as "no match".
    echo '> checking the release pass resolves no test-support feature'
    release_tree=$(cargo tree --workspace --edges normal,build,features --prefix none --locked)
    if grep -qF 'feature "test-support"' <<<"$release_tree"; then
      echo "error: a 'test-support' feature is on without dev-dependencies, so the release pass below would lint the test shape, not what 'cargo build --release' compiles:" >&2
      grep -F 'feature "test-support"' <<<"$release_tree" | sort -u >&2
      echo "       A member enables it from [dependencies]; move that edge to [dev-dependencies]." >&2
      exit 1
    fi
    # Positive control, as for `fuser`: the probe must see the feature where
    # it is on, or "off" and "renamed" look the same.
    test_tree=$(cargo tree --workspace --edges normal,build,dev,features --prefix none --locked)
    if ! grep -qF 'feature "test-support"' <<<"$test_tree"; then
      echo "error: no 'test-support' feature is resolved even with dev-dependencies, so the check above proves nothing. Point it at the feature the tests now enable." >&2
      exit 1
    fi
    echo '> clippy --lib --bins (release)'
    cargo clippy --workspace --lib --bins --locked -- -D warnings
    echo '> fmt'
    cargo fmt --check ${qualityCrates}
  '';
  # The write half of `lint`, and it must select the same code — a `fix` that
  # only reaches the root package leaves the member lints `lint` reports with
  # no automated fix at all. `clippy --fix` rather than `cargo fix`: it applies
  # clippy's machine-applicable suggestions as well as rustc's, and clippy's are
  # what `lint` fails on. The `--no-default-features` line carries the same
  # exclusions for the same reason as in `lint`; without it CI reports a lint in
  # `stub.rs` that `fix` cannot reach. The release line (`--lib --bins`) is
  # there for the same reason: an unused import in code only the release shape
  # compiles is machine-applicable, and the other passes never see it.
  # `tests/root/lint_gate.rs` asserts the two scripts select the same code.
  scripts.fix.exec = ''
    set -euo pipefail
    cargo clippy --fix --workspace --all-targets --allow-dirty --allow-staged
    # Per-selection resolve for the feature-off arm, as in `lint`.
    unset __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS CARGO_UNSTABLE_FEATURE_UNIFICATION CARGO_RESOLVER_FEATURE_UNIFICATION
    cargo clippy --fix --workspace --exclude e2e --exclude plugingo-e2e --exclude testkit --exclude bench --all-targets --no-default-features --allow-dirty --allow-staged
    cargo clippy --fix --workspace --lib --bins --allow-dirty --allow-staged
    cargo fmt ${qualityCrates}
  '';
  # Test everything. The default pass covers all crates with default features; the
  # targeted passes exercise the feature-gated transport code, off by default:
  # the stabby host loader/adapters (plugin-stabby `host`) and the stabby guest
  # serving (plugin-sdk `stabby` — the SDK is transport-agnostic by default).
  # `bin-e2e` is excluded on purpose: it drives *shipped artifacts*, not this
  # source tree, and has no meaning without a staged dist. Run it with `e2e`.
  #
  # Every pass runs and every failure is reported: `--no-fail-fast` inside each
  # pass, and no `&&` between them, with the script exiting non-zero if any pass
  # failed. One red test binary used to stop the rest of the workspace from
  # running at all, so a single unrelated failure (a Docker test on a machine
  # with the daemon down) hid everything after it and cost a second full run.
  #
  # Each pass is `cargo nextest run` followed by `cargo test --doc`: nextest
  # schedules every test binary at once and runs each test in its own process,
  # but it does not run doctests, so without the second call the doc examples
  # would silently stop being tested. CI selects the nextest profile with
  # `NEXTEST_PROFILE=ci` (`.config/nextest.toml`: a per-test timeout, no
  # retries).
  #
  # `TST_SCOPE` replaces the first pass's package selection — `--workspace
  # --exclude bin-e2e` by default — and nothing else. CI uses it to run the
  # workspace minus `plugingo-e2e`, which runs sharded on its own; locally,
  # e.g. `TST_SCOPE='-p engine -p proc -p e2e' tst`.
  #
  # Extra args pass through to every call, so only a test-name filter and
  # `-- --exact|--skip|--ignored|--include-ignored|--nocapture` make sense
  # (`--test x` or `-p x` would fail the passes that have no such target, and
  # nextest rejects `-- --test-threads=N`; use `-j N` before the filter). With
  # args, a pass that matches no test only warns (`--no-tests=warn`), because a
  # filter aimed at one crate matches nothing in the two feature passes; a bare
  # `tst` that runs no test at all fails (`--no-tests=fail`).
  # `tests/root/tst_script.rs` runs this text against a stub cargo. `rc`, not
  # `status`: that name is read-only in zsh.
  scripts.tst.exec = ''
    rc=0
    no_tests=fail
    if [ "$#" -gt 0 ]; then no_tests=warn; fi
    scope="--workspace --exclude bin-e2e"
    if [ -n "$TST_SCOPE" ]; then scope="$TST_SCOPE"; fi
    # $scope is unquoted on purpose: it is a list of cargo flags.
    cargo nextest run --locked --no-fail-fast --no-tests="$no_tests" $scope "$@" || rc=$?
    cargo test --locked --no-fail-fast --doc $scope "$@" || rc=$?
    cargo nextest run --locked --no-fail-fast --no-tests="$no_tests" -p plugin-stabby --features host "$@" || rc=$?
    cargo test --locked --no-fail-fast --doc -p plugin-stabby --features host "$@" || rc=$?
    cargo nextest run --locked --no-fail-fast --no-tests="$no_tests" -p plugin-sdk --features stabby "$@" || rc=$?
    cargo test --locked --no-fail-fast --doc -p plugin-sdk --features stabby "$@" || rc=$?
    exit "$rc"
  '';

  # Binary end-to-end suite: black-box tests against the artifacts CI publishes
  # (the `heph` binary + the plugin cdylibs), plus one test-only cdylib the
  # build job uploads but never publishes (`plugin-entrypoint-test-cdylib`,
  # staged as `test-entrypoint-plugin.<ext>`). ONE entrypoint, identical
  # locally and in CI — the only difference is where the artifacts come from:
  #
  #   e2e                      # build them from this tree (local default)
  #   HEPH_E2E_FROM=dist e2e   # use an already-downloaded set (CI)
  #
  # Both branches converge on the same normalized layout, so the tests never
  # learn which one ran. Extra args pass through to cargo test (e.g.
  # `e2e tui_pty -- --nocapture`).
  scripts.e2e.exec = ''
    set -euo pipefail

    case "$(uname -s)" in
      Darwin) os=darwin; ext=dylib ;;
      *)      os=linux;  ext=so ;;
    esac
    case "$(uname -m)" in
      arm64|aarch64) arch=arm64 ;;
      *)             arch=amd64 ;;
    esac

    target="$(target-dir .)"

    # Stage into a directory unique to THIS run. Worktrees no longer share one
    # target dir, but two `e2e` runs in the *same* worktree — another terminal,
    # or a re-run started before the first finished — still collide: a fixed
    # path would let the second `rm -rf` the binaries the first is still running
    # tests against, and the failure would surface as an unrelated test blowing
    # up somewhere else. mktemp costs one copy of three files and removes the
    # whole class.
    dist_root="$target/e2e-dist"
    mkdir -p "$dist_root"
    dist="$(mktemp -d "$dist_root/run.XXXXXXXX")"
    # Keep the staged artifacts for inspection with HEPH_E2E_KEEP_DIST=1.
    if [ -z "''${HEPH_E2E_KEEP_DIST:-}" ]; then
      trap 'rm -rf "$dist"' EXIT
    else
      trap 'echo "staged artifacts kept at $dist"' EXIT
    fi

    if [ -n "''${HEPH_E2E_FROM:-}" ]; then
      # CI: artifacts downloaded from the `build` job, still carrying their
      # per-platform names. Strip the suffix so the tests see one layout.
      src="$HEPH_E2E_FROM"
      cp "$src/heph_''${os}_''${arch}"                 "$dist/heph"
      cp "$src/heph-go-plugin_''${os}_''${arch}.$ext"  "$dist/heph-go-plugin.$ext"
      cp "$src/heph-gh-plugin_''${os}_''${arch}.$ext" "$dist/heph-gh-plugin.$ext"
      cp "$src/heph-oci-plugin_''${os}_''${arch}.$ext" "$dist/heph-oci-plugin.$ext"
      cp "$src/heph-devenv-plugin_''${os}_''${arch}.$ext" "$dist/heph-devenv-plugin.$ext"
      # A test fixture, not a shipped artifact: named `test-*` so that
      # `upload_artifacts`' `heph*` pattern never publishes it.
      cp "$src/test-entrypoint-plugin_''${os}_''${arch}.$ext" "$dist/test-entrypoint-plugin.$ext"
    else
      # Local: build the same artifacts the build job builds, the same way (one
      # invocation so cargo overlaps their LTO tails — see heph.yml).
      # Plus the test-only entrypoint cdylib, which the build job also builds
      # (and uploads unpublished). Without the local shell's workspace-wide
      # feature unification (see `enterShell`): the build job does not have it.
      env -u __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS -u CARGO_UNSTABLE_FEATURE_UNIFICATION -u CARGO_RESOLVER_FEATURE_UNIFICATION \
        cargo build --release --locked --bin heph --lib -p heph -p plugin-go-cdylib -p plugin-gh-cdylib -p plugin-oci-cdylib -p plugin-devenv-cdylib -p plugin-entrypoint-test-cdylib
      out="$target/release"

      # cargo's build lock covers the build but not the gap between it and the
      # copy below. Worktrees no longer share `release/`, which removes the
      # cross-worktree case — but a second build in *this* worktree (another
      # terminal, an editor's check-on-save, a rust-analyzer run) landing in
      # that gap still hands this run different bytes, and every assertion would
      # still pass. Fingerprint the artifacts around the copy so that becomes a
      # loud failure instead of a green run against the wrong binary.
      # Selected by which `stat` is on PATH, not by `$os`: the devenv shell puts
      # GNU coreutils ahead of /usr/bin on macOS too, so keying this off `darwin`
      # ran BSD syntax against GNU stat (`-f` there means "filesystem") and every
      # local `e2e` on a Mac died before running a single test.
      fingerprint() {
        stat -c '%i %s %Y' "$@" 2>/dev/null || stat -f '%i %z %m' "$@"
      }
      before="$(fingerprint "$out/heph" "$out/libplugin_go_cdylib.$ext" "$out/libplugin_gh_cdylib.$ext" "$out/libplugin_oci_cdylib.$ext" "$out/libplugin_devenv_cdylib.$ext" "$out/libplugin_entrypoint_test_cdylib.$ext")"

      cp "$out/heph"                       "$dist/heph"
      cp "$out/libplugin_go_cdylib.$ext"   "$dist/heph-go-plugin.$ext"
      cp "$out/libplugin_gh_cdylib.$ext"  "$dist/heph-gh-plugin.$ext"
      cp "$out/libplugin_oci_cdylib.$ext"  "$dist/heph-oci-plugin.$ext"
      cp "$out/libplugin_devenv_cdylib.$ext" "$dist/heph-devenv-plugin.$ext"
      cp "$out/libplugin_entrypoint_test_cdylib.$ext" "$dist/test-entrypoint-plugin.$ext"

      after="$(fingerprint "$out/heph" "$out/libplugin_go_cdylib.$ext" "$out/libplugin_gh_cdylib.$ext" "$out/libplugin_oci_cdylib.$ext" "$out/libplugin_devenv_cdylib.$ext" "$out/libplugin_entrypoint_test_cdylib.$ext")"
      if [ "$before" != "$after" ]; then
        echo "e2e: $out changed while staging — another build in this" >&2
        echo "e2e: worktree raced this one. Re-run." >&2
        exit 1
      fi

      if [ "$os" = "darwin" ]; then
        # Same post-processing the shipped macOS artifacts get, so a local run
        # tests the same bytes CI would publish.
        for f in "$dist/heph" "$dist/heph-go-plugin.$ext" "$dist/heph-gh-plugin.$ext" "$dist/heph-oci-plugin.$ext" "$dist/heph-devenv-plugin.$ext" "$dist/test-entrypoint-plugin.$ext"; do
          bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$f"
        done
      fi

      # Stamp the version slot, for the same reason as the macOS step above:
      # the shipped artifacts get this patch (see the `build` job in
      # .github/workflows/heph.yml), so a local run must too. The version is no
      # longer compiled in, so without this a locally staged binary reports
      # `v0.0.0-dev` — and `crates/bin-e2e`'s assertion that a shipped artifact
      # is never the dev sentinel would fail locally while passing in CI, which
      # is the exact CI-vs-local split that assertion exists to prevent.
      #
      # After macos-portable.sh, not before: both re-sign, and this one must
      # have the last word or the signature covers pre-patch bytes.
      version="$(bash "$DEVENV_ROOT/.github/workflows/version.sh")"
      for f in "$dist/heph" "$dist/heph-go-plugin.$ext" "$dist/heph-gh-plugin.$ext" "$dist/heph-oci-plugin.$ext" "$dist/heph-devenv-plugin.$ext" "$dist/test-entrypoint-plugin.$ext"; do
        bash "$DEVENV_ROOT/scripts/patch-slot.sh" "$f" "version=$version"
      done
    fi

    # download-artifact does not preserve the executable bit.
    chmod +x "$dist/heph"

    export HEPH_E2E_DIST="$dist"
    # --no-fail-fast: each test file is a separate binary, and cargo stops at the
    # first one that fails. A CI run that spends 20 minutes building artifacts
    # should report every broken seam it found, not just the first.
    cargo test --locked -p bin-e2e --no-fail-fast "''${@}"
  '';

  # Cargo's target directory for *this checkout* — the one cargo writes to,
  # asked rather than assumed.
  #
  # Anchored at `$DEVENV_ROOT`, not `$PWD`. Every caller means "the heph I
  # built", and heph is a build tool you deliberately run against some other
  # project: `cd ~/someproject && run-release build //...`. Resolving from
  # `$PWD` breaks that outright outside a cargo workspace, and does something
  # worse inside one — it silently resolves to *that* project's `target/` and
  # looks for heph there.
  #
  # `locate-project` rather than a bare `$DEVENV_ROOT/target` so the answer
  # still comes from cargo; it resolves no dependencies, so this is cheap.
  #
  # A script that has just run `cargo build` passes `.`: it built the
  # workspace it was run from, and its artifacts are in *that* target dir. The
  # shell's `$DEVENV_ROOT` is wherever it was started, which in another
  # worktree is the wrong checkout — `e2e` there built the worktree, then
  # staged and tested the main checkout's stale binaries, green.
  # `tests/root/target_dir_script.rs` holds every building script to this.
  scripts.target-dir.exec = ''
    set -euo pipefail
    root="$(cd "''${1:-$DEVENV_ROOT}" && cargo locate-project --workspace --message-format plain)"
    echo "''${root%/Cargo.toml}/target"
  '';

  scripts.build-profile.exec = ''cargo build --profile profiling'';
  scripts.run-profile.exec = ''"$(target-dir)"/profiling/heph "''${@}"'';
  scripts.run-samply-profile.exec = ''samply record --unstable-presymbolicate "$(target-dir)"/profiling/heph "''${@}"'';

  scripts.build-release.exec = ''cargo build --profile release'';
  scripts.run-release.exec = ''"$(target-dir)"/release/heph "''${@}"'';

  scripts.rheph.exec = ''cargo run -q --profile release -- "''${@}"'';
  scripts.pheph.exec = ''cargo run -q --profile profiling -- "''${@}"'';
  scripts.dheph.exec = ''cargo run -q --profile dev -- "''${@}"'';

  # Start a Claude Code session in HEPH release-candidate mode: HEPH_RC=1
  # triggers the SessionStart hook (checkout master + ff-only pull) and the
  # session opens in a fresh git worktree.
  scripts.ccrc.exec = ''HEPH_RC=1 claude rc --spawn=worktree "''${@}"'';

  scripts.rsync-to.exec = ''cd $DEVENV_ROOT && rsync -avz --exclude='.heph/' --exclude='.heph3/' --exclude='.claude/' --exclude='**/.claude/' --exclude='target/' --exclude='.devenv/' --exclude='.git/' $DEVENV_ROOT/ "''${@}"'';

  scripts.install-dev.exec = ''
    sed "s|<HEPH_SRC_ROOT>|$(pwd)|g" < $DEVENV_ROOT/scripts/dev.sh > /tmp/heph
    chmod +x /tmp/heph
    mkdir -p $(dirname "${binLocation}")
    mv /tmp/heph "${binLocation}"
  '';

  # Install the go plugin (cdylib + manifest) into the user-global ~/.heph dir, so
  # an installed `heph3` can load it from any workspace via
  # `plugins: - { identifier: { path: ~/.heph/plugins/go/heph-go-plugin.json } }`.
  # Always a release build — it's a runtime artifact. The cdylib keeps its native
  # extension (.so on Linux, .dylib on macOS); the manifest (one host artifact,
  # path = the sibling cdylib) is emitted by tools/pluginmanifest.
  scripts.install-go-plugin.exec = ''
    cargo build --release -p plugin-go-cdylib
    target="$(target-dir .)"
    if [ "$(uname -s)" = "Darwin" ]; then
      lib="$target/release/libplugin_go_cdylib.dylib"
      name="heph-go-plugin.dylib"
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$lib"
    else
      lib="$target/release/libplugin_go_cdylib.so"
      name="heph-go-plugin.so"
    fi
    dest="$HOME/.heph/plugins/go"
    mkdir -p "$dest"
    cp "$lib" "$dest/$name.new"
    mv -f "$dest/$name.new" "$dest/$name"
    # `-host-path` is the sibling basename recorded in the manifest (heph
    # resolves it against the manifest dir); `-checksum-from` is the real file
    # to hash — the just-installed dylib at $dest, which is NOT under this tool's
    # cwd, so the two must be passed separately.
    ( cd "$DEVENV_ROOT/tools/pluginmanifest" \
        && go run . -name go -host-path "$name" -checksum-from "$dest/$name" -out "$dest/heph-go-plugin.json" )
    echo "installed go plugin -> $dest"
  '';

  # Build + install the GitHub plugin (a cdylib + manifest: the Actions
  # reporting hook and the release-asset functions), the same
  # publish flow as `install-go-plugin`. Reference it from config with a `path:`
  # entry (e.g. in a `ci.hephconfig` profile overlay, enabled via HEPH_PROFILES).
  scripts.install-gh-plugin.exec = ''
    cargo build --release -p plugin-gh-cdylib
    target="$(target-dir .)"
    if [ "$(uname -s)" = "Darwin" ]; then
      lib="$target/release/libplugin_gh_cdylib.dylib"
      name="heph-gh-plugin.dylib"
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$lib"
    else
      lib="$target/release/libplugin_gh_cdylib.so"
      name="heph-gh-plugin.so"
    fi
    dest="$HOME/.heph/plugins/gh"
    mkdir -p "$dest"
    cp "$lib" "$dest/$name.new"
    mv -f "$dest/$name.new" "$dest/$name"
    ( cd "$DEVENV_ROOT/tools/pluginmanifest" \
        && go run . -name gh -host-path "$name" -checksum-from "$dest/$name" -out "$dest/heph-gh-plugin.json" )
    echo "installed gh plugin -> $dest"
  '';

  # Build + install the devenv exec-runner plugin (a cdylib + manifest), the same
  # publish flow as `install-gh-plugin`. Reference it from config with a
  # `path: ~/.heph/plugins/devenv/heph-devenv-plugin.json` entry.
  # Build + install the OCI plugin (a cdylib + manifest), the same publish flow
  # as `install-gh-plugin`. Reference it from config with a
  # `path: ~/.heph/plugins/oci/heph-oci-plugin.json` entry.
  scripts.install-oci-plugin.exec = ''
    cargo build --release -p plugin-oci-cdylib
    target="$(target-dir .)"
    if [ "$(uname -s)" = "Darwin" ]; then
      lib="$target/release/libplugin_oci_cdylib.dylib"
      name="heph-oci-plugin.dylib"
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$lib"
    else
      lib="$target/release/libplugin_oci_cdylib.so"
      name="heph-oci-plugin.so"
    fi
    dest="$HOME/.heph/plugins/oci"
    mkdir -p "$dest"
    cp "$lib" "$dest/$name.new"
    mv -f "$dest/$name.new" "$dest/$name"
    ( cd "$DEVENV_ROOT/tools/pluginmanifest" \
        && go run . -name oci -host-path "$name" -checksum-from "$dest/$name" -out "$dest/heph-oci-plugin.json" )
    echo "installed oci plugin -> $dest"
  '';

  scripts.install-devenv-plugin.exec = ''
    cargo build --release -p plugin-devenv-cdylib
    target="$(target-dir .)"
    if [ "$(uname -s)" = "Darwin" ]; then
      lib="$target/release/libplugin_devenv_cdylib.dylib"
      name="heph-devenv-plugin.dylib"
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$lib"
    else
      lib="$target/release/libplugin_devenv_cdylib.so"
      name="heph-devenv-plugin.so"
    fi
    dest="$HOME/.heph/plugins/devenv"
    mkdir -p "$dest"
    cp "$lib" "$dest/$name.new"
    mv -f "$dest/$name.new" "$dest/$name"
    ( cd "$DEVENV_ROOT/tools/pluginmanifest" \
        && go run . -name devenv -host-path "$name" -checksum-from "$dest/$name" -out "$dest/heph-devenv-plugin.json" )
    echo "installed devenv plugin -> $dest"
  '';

  # The counterpart to every `install-<name>-plugin` above: instead of building a
  # cdylib from this tree, install the plugin manifests published alongside the
  # *installed* binary — the release `heph version` reports.
  #
  # It matters which one you want. A cdylib and the host are linked at load time
  # through stabby, so a plugin built from a different commit than the binary
  # loading it fails the ABI check with a page of type-report text and no hint
  # about the cause. Building from source is right while developing a plugin;
  # this is right for running an installed `heph` (the `example/` workspace, say,
  # whose `.hephconfig2` names the go, devenv and oci plugins by path).
  #
  # Which plugins it installs is whatever the release published, not a list kept
  # here — a new plugin needs no change. The released manifests reference their
  # cdylibs by `url` + `sha256`, so nothing is downloaded per-platform here:
  # heph pulls and verifies the one matching the host on first load.
  #
  #   install-release-plugins                 # from `heph version`
  #   install-release-plugins --bin heph3     # ask a different binary
  #   install-release-plugins --version vX    # skip asking, pin a tag
  #   install-release-plugins --dry-run
  scripts.install-release-plugins.exec = ''
    python3 "$DEVENV_ROOT/scripts/install-release-plugins.py" "''${@}"
  '';

  scripts.install-dev-build.exec = ''
    cargo build
    mkdir -p $(dirname "${binLocation}")
    # Atomic replace (new inode) — overwriting the binary in place leaves macOS
    # holding the previous code-signature for that path and SIGKILLs the next run.
    cp "$(target-dir .)"/debug/heph "${binLocation}.new"
    mv -f "${binLocation}.new" "${binLocation}"
    install-go-plugin
  '';

  scripts.install-release-build.exec = ''
    cargo build --release
    bin="$(target-dir .)/release/heph"
    if [ "$(uname -s)" = "Darwin" ]; then
      # The nix toolchain hard-links libiconv against its /nix/store path, which
      # dyld aborts on once that store path is GC'd ("Killed"). Rewrite to the
      # OS /usr/lib copy and re-sign ad-hoc so the installed binary keeps
      # launching — same treatment the shipped CI artifact gets.
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$bin"
    fi
    mkdir -p $(dirname "${binLocation}")
    # Atomic replace (new inode): overwriting in place keeps macOS's cached
    # code-signature for the old bytes, which SIGKILLs the next run on Apple
    # Silicon. `mv` swaps the path to a fresh inode so AMFI re-validates.
    cp "$bin" "${binLocation}.new"
    mv -f "${binLocation}.new" "${binLocation}"
    install-go-plugin
  '';


  # https://devenv.sh/basics/
  #
  # No `CARGO_TARGET_DIR` export. Every worktree used to be pointed at one
  # shared target dir so dependencies were compiled once rather than per
  # worktree — a job kache now does properly: it keys on content rather than on
  # a directory, shares across worktrees *and* machines through R2, and on a
  # copy-on-write filesystem (APFS, btrfs, XFS-with-reflink) a restored
  # `target/` costs almost no additional disk. Cargo's own per-workspace
  # default is what runs now.
  #
  # The override was not free. One directory written by concurrent builds from
  # different worktrees is a race: `scripts.e2e` still fingerprints `release/`
  # around its copy because a build from elsewhere landing in that window would
  # otherwise hand it another branch's binary with every assertion still
  # passing. It also left `target-verify/` behind as a workaround for the same
  # poisoning. Scripts locate the target dir with `target-dir` instead, which
  # asks cargo rather than assuming.
  # `ld64.heph` (above) execs `$HEPH_DARWIN_LD`. Resolving ld-prime costs
  # an `xcrun` and an `ld -v`, about 40ms — a tenth of a debug link — so it is
  # done once per shell, not once per link.
  #
  # A local mac shell packs debug builds' debug info into a `.dSYM` per binary
  # (`split-debuginfo = "packed"`). Cargo's macOS default, `unpacked`, leaves
  # the binary's object files beside it in `build/<pkg>/<hash>/out/` for its
  # debug map, and nothing ever deletes them: every incremental session names
  # its codegen units afresh, so each edit of a crate adds a new set. One
  # worktree held 4.7 GB of them, a third of it referenced by no binary, and
  # `core`'s test binary alone had 784 beside it. Packed, rustc runs `dsymutil`
  # after the link and deletes the objects. Backtraces keep file:line; kache
  # stores the `.dSYM` rustc wrote instead of running `dsymutil` again.
  #
  # The cost is the `dsymutil` run on every debug link: +0.7s on `core`'s
  # test binary, 2-4s and ~1.5 GB of memory on a 250-300 MB one (`e2e`,
  # `heph`). Linux embeds the DWARF in the binary and has no loose objects, so
  # this is macOS only. CI is left alone: its runners are thrown away, and its
  # cache keys must not move.
  #
  # Local shells resolve features once for the whole workspace, whatever `-p` a
  # command selects. Stable cargo unifies a dependency's features only across
  # the selected packages, so `cargo test -p engine`, `cargo test -p e2e` and
  # `cargo clippy --workspace` each built their own copy of every shared crate,
  # and each new `-p` set an agent ran added another: 21 copies of `engine` in
  # one worktree's `target/` after a day. With this, every test build shares one
  # copy per crate. What still splits is a plain `cargo build` (no dev-dependency
  # features), check vs build, and the profile.
  #
  # `resolver.feature-unification` is nightly-only in cargo 1.100; the channel
  # override unlocks it for cargo alone (rustc and build scripts still see a
  # stable toolchain). CI runs in this shell too and is left alone: it builds
  # the release artifacts, and should build them as cargo does by default.
  # `scripts.e2e` drops these for its release build for the same reason.
  # `tests/root/feature_unification.rs` fails if cargo stops honoring them.
  enterShell = ''
    if [ -z "''${CI:-}" ]; then
      export __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS=nightly
      export CARGO_UNSTABLE_FEATURE_UNIFICATION=true
      export CARGO_RESOLVER_FEATURE_UNIFICATION=workspace
    fi
  '' + lib.optionalString pkgs.stdenv.isDarwin ''
    if [ -z "''${CI:-}" ]; then
      export CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=packed
    fi
    export HEPH_DARWIN_LD=ld64.lld
    _heph_ld=$(env -u DEVELOPER_DIR /usr/bin/xcrun --find ld 2>/dev/null) || _heph_ld=
    # `PROJECT:ld-1230.1` is ld-prime; ld64 prints `PROJECT:ld64-954.16`.
    _heph_v=$([ -n "$_heph_ld" ] && "$_heph_ld" -v 2>&1 | sed -n 's/.*PROJECT:ld-\([0-9]*\).*/\1/p')
    if [ "$_heph_v" -ge 1000 ] 2>/dev/null; then export HEPH_DARWIN_LD=$_heph_ld; fi
    unset _heph_ld _heph_v
  '';

  # https://devenv.sh/tests/
  enterTest = ''
    echo "Running tests"
    git --version | grep --color=auto "${pkgs.git.version}"
  '';

  # https://devenv.sh/git-hooks/
  # git-hooks.hooks.shellcheck.enable = true;

  # See full reference at https://devenv.sh/reference/options/
}
