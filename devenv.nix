{ pkgs, lib, config, inputs, ... }:

let
  # Go's own nixpkgs (see `go` under `packages`). The exact patch is asserted,
  # not just the minor. A patch can change the export data format, as Go 1.27.2
  # did, and heph-govet must be built with a Go at least as new as the one that
  # compiled what it reads. A `devenv update nixpkgs-go` that moves Go fails
  # here until the pins below move with it.
  goPkgs = import inputs.nixpkgs-go { system = pkgs.stdenv.system; };
  go =
    assert lib.assertMsg (goPkgs.go_1_27.version == "1.27.4")
      "nixpkgs-go has go ${goPkgs.go_1_27.version}, but heph pins 1.27.4: move DEFAULT_GO_VERSION (crates/plugin-go/src/plugingo/toolchain.rs), the hermetic checksums in crates/plugingo-e2e/tests/common/mod.rs and the repo's go.mod files with it";
    goPkgs.go_1_27;

  # kache is the `RUSTC_WRAPPER` (see `env.RUSTC_WRAPPER` below). It is not in
  # nixpkgs, and the upstream flake builds it from source against a pinned
  # toolchain. Every cold CI runner would wait for that build before its shell
  # starts. The published release binaries are self-contained (static musl on
  # Linux, signed Mach-O on darwin), so fetch those: ~2s and no compile.
  #
  # To bump it, change `version`, then derive each `hash` again. Upstream
  # publishes a `<asset>.sha256` next to every asset, and
  #   nix hash convert --hash-algo sha256 --to sri <hex>
  # turns that hex into the SRI form below. Nix verifies each hash when it
  # fetches the asset, so a wrong one is an error.
  #
  # A bump that changes kache's cache key format also needs a new R2 prefix
  # (`.github/actions/setup-nix`). The old entries, which nothing can hit, then
  # age out in a prefix of their own. The release notes say when the format
  # changes ("Cache keys move from version N to M"); 2.2.0 is key version 35.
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
    # fallback), and the `kache-cl`/`kache-clang-cl` C launchers. The client and
    # the engine must come from the same release and sit in the same directory,
    # where the client looks for the engine.
    sourceRoot = ".";
    dontBuild = true;
    # Static musl / already-signed Mach-O. patchelf would only break the former
    # (there is no interpreter to rewrite) and invalidate the latter's signature.
    dontPatchELF = true;
    dontStrip = true;
    # `kache-rustc` is the name that `RUSTC_WRAPPER` uses. The C launchers are
    # left out, because C is deliberately not cached here. The comment on
    # `env.RUSTC_WRAPPER` gives the reasons for both.
    installPhase = ''
      install -Dm755 kache $out/bin/kache
      install -Dm755 kache-engine $out/bin/kache-engine
      ln -s kache $out/bin/kache-rustc
    '';
  };

  # cargo-zigbuild is the cross-linking driver behind both Linux release builds
  # (see the zigbuild comment in `.github/workflows/heph.yml`).
  #
  # It must be 0.23 or newer. rustc 1.99 passes `-Wl,--fix-cortex-a53-843419` to
  # the linker for aarch64-unknown-linux-gnu, and zig rejects it ("unsupported
  # linker arg"). 0.23 strips that flag. An older version forwards it, and the
  # linux/arm64 cross build fails at link. The cross build also needs the fixes
  # for zig 0.17 in 0.24.1 (no `-Wl,-O1`, response-file quoting), and nixpkgs'
  # rolling input ships 0.23.4.
  #
  # So take the published release binary, as for kache: static musl on Linux,
  # Mach-O on darwin. The version then moves only here. Unlike kache's, the
  # tarball has a `cargo-zigbuild-<target>/` directory at the root, which the
  # default unpack enters, so there is no `sourceRoot` here.
  #
  # Only the systems that run it get the prebuilt: x86_64-linux (CI
  # cross-compiles both Linux targets on the amd64 runner) and aarch64-darwin
  # (the local shell). Every other system keeps nixpkgs' package. For
  # aarch64-linux, upstream ships no static musl asset (only a glibc one), and
  # that system never cross-compiles.
  # Bump it as described for kache above.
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

  binLocation = "$HOME/.local/bin/heph3";

  # Every plugin heph ships as its own cdylib, by name `p`: crate
  # `plugin-<p>-cdylib`, library `libplugin_<p>_cdylib.<ext>`, staged as
  # `plugin-<p>.<ext>`, released as the crate's `plugin.json` says. Each
  # gets an `install-<p>-plugin` script (`installPlugin` below), and `e2e`
  # stages every one of them. The release build keeps its own copy of this list
  # (`CDYLIB_PLUGINS` in `.github/workflows/heph.yml`). A new plugin goes in
  # both, in the same order: `tests/root/ci_gate.rs`
  # (`cdylib_plugins_match_devenv`) fails until the two agree.
  plugins = [
    "go"
    # The GitHub Actions reporting hook and the release-asset functions.
    # Reference it from config with a `path:` entry (e.g. in a
    # `ci.hephconfig` profile overlay, enabled via HEPH_PROFILES).
    "gh"
    "oci"
    # The cloud plugins: credential presenters, and the `s3://`/`gs://`/`az://`
    # remote-cache backends.
    "aws"
    "gcp"
    "k8s"
    "azure"
    # The devenv exec runner.
    "devenv"
    # A proof of concept: a host for plugins that are WebAssembly modules.
    "wasm"
  ];

  # What `e2e` stages: every plugin above, plus one test-only cdylib that the
  # build job uploads but never publishes. It is named `test-*` so that
  # `upload_artifacts`' `heph*` pattern never publishes it.
  e2eCdylibs =
    map (p: {
      crate = "plugin-${p}-cdylib";
      lib = "libplugin_${p}_cdylib";
      staged = "plugin-${p}";
    }) plugins
    ++ [{
      crate = "plugin-entrypoint-test-cdylib";
      lib = "libplugin_entrypoint_test_cdylib";
      staged = "test-entrypoint-plugin";
    }];
  # `f c` for each of `e2eCdylibs`, one line each, to interpolate into `e2e`.
  # `sep` goes between two lines. It is a newline and the indentation of the next
  # line in the script, with ` \` in front when the lines are the words of one
  # shell command. It needs the indentation because Nix strips the common
  # indentation of a '' block from its own text only, not from what is
  # interpolated into it.
  e2eLines = sep: f: lib.concatMapStringsSep sep f e2eCdylibs;

  # `install-<p>-plugin`: build plugin `p`'s cdylib and install it, with a
  # manifest, into the user-global ~/.heph dir, so an installed `heph3` can load
  # it from any workspace via
  # `plugins: - path: ~/.heph/plugins/go/plugin-go.json`.
  # It is always a release build, because it is a runtime artifact. The manifest
  # is the crate's own `plugin.json`, whose `local` variant for this machine
  # names the library: a `local` asset is only accepted from a `path:` entry.
  # The last step removes what an older install left: its files, which were
  # named `heph-<p>-plugin*`, and the checksum of a released manifest.
  # The go plugin's `heph-govet` is built with it, so the two always match. The
  # first build takes minutes; later ones use Go's build cache.
  installPlugin = p: ''
    set -e
    cargo build --release -p plugin-${p}-cdylib
    target="$(target-dir .)"
    root="$(dirname "$(cargo locate-project --workspace --message-format plain)")"
    case "$(uname -m)" in
      arm64 | aarch64) arch=arm64 ;;
      *) arch=amd64 ;;
    esac
    if [ "$(uname -s)" = "Darwin" ]; then
      lib="$target/release/libplugin_${p}_cdylib.dylib"
      name="plugin-${p}_darwin_$arch.dylib"
      bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$lib"
    else
      lib="$target/release/libplugin_${p}_cdylib.so"
      name="plugin-${p}_linux_$arch.so"
    fi
    dest="$HOME/.heph/plugins/${p}"
    manifest="plugin-${p}.json"
    mkdir -p "$dest"
    cp "$lib" "$dest/$name.new"
    mv -f "$dest/$name.new" "$dest/$name"
    ${lib.optionalString (p == "go") ''"$root/tools/heph-govet/package.sh" "$dest"''}
    cp "$root/crates/plugin-${p}-cdylib/plugin.json" "$dest/$manifest.new"
    mv -f "$dest/$manifest.new" "$dest/$manifest"
    if [ -e "$dest/heph-${p}-plugin.json" ]; then
      echo "note: heph-${p}-plugin.json is now $manifest; change the path: in your .hephconfig"
    fi
    rm -f "$dest/heph-${p}-plugin"* "$dest/$manifest.sha256"
    echo "installed ${p} plugin -> $dest"
  '';
  installPluginScripts = lib.listToAttrs (map (p:
    lib.nameValuePair "install-${p}-plugin" { exec = installPlugin p; }
  ) plugins);

  # The crates `cargo fmt` covers in `lint` and `fix`: every hand-written one.
  # `tests/root/lint_gate.rs` fails when a workspace member is missing here.
  qualityCrateNames = [
    "heph"
    "e2e"
    "bin-e2e"
    "testkit"
    "tls-testkit"
    "plugingo-e2e"
    "htspec-derive"
    "core"
    "config"
    "coreutils"
    "template"
    "sqlite"
    "walk"
    "proc"
    "execrunner"
    "ca-roots"
    "model"
    "attach"
    "sandboxfuse"
    "plugin"
    "plugin-abi"
    "plugin-link-native"
    "host-api"
    "plugin-sdk"
    "plugin-runtime"
    "plugin-testkit"
    "plugin-example"
    "plugin-go-cdylib"
    "builtins"
    "plugin-buildfile"
    "driver-support"
    "driver-bridge"
    "plugin-exec"
    "plugin-nix"
    "plugin-devenv"
    "plugin-devenv-cdylib"
    "plugin-http"
    "plugin-oci"
    "plugin-query"
    "plugin-go"
    "plugin-gh"
    "plugin-gh-cdylib"
    "plugin-aws"
    "plugin-aws-cdylib"
    "plugin-gcp"
    "plugin-gcp-cdylib"
    "plugin-k8s"
    "plugin-k8s-cdylib"
    "plugin-azure"
    "plugin-azure-cdylib"
    "archive"
    "plugin-archive"
    "plugin-store"
    "plugin-oci-cdylib"
    "plugin-entrypoint-test-cdylib"
    "plugin-test-fixture"
    "plugin-test-fixture-cdylib"
    "plugin-wasm-cdylib"
    "telemetry"
    "tui"
    "lock"
    "fetch"
    "selfupdate"
    "cache-objstore"
    "engine"
    "xstarlark-fmt"
    "bench-corpus"
    "bench"
    "output"
    "output-derive"
    "protogen"
    "comment-check"
  ];
  qualityCrates = lib.concatMapStringsSep " " (c: "-p ${c}") qualityCrateNames;

  # The members the `fuse-sandbox`-off passes leave out: `lint`'s `cargo tree
  # -i fuser` probe and its `--no-default-features` clippy pass, and `fix`'s.
  # Each depends on the root `heph` package with default features on, and
  # cargo unifies features across the selection. So selecting any of them
  # switches `fuse-sandbox` back on, and the pass lints the code for the feature
  # on (see the comment above `scripts.lint`). `tests/root/lint_gate.rs` derives
  # the set from the members' manifests and fails on a missing name or an extra
  # one.
  clippyExcludeNames = [
    "e2e"
    "plugingo-e2e"
    "testkit"
    "bench"
  ];
  clippyExcludes = lib.concatMapStringsSep " " (c: "--exclude ${c}") clippyExcludeNames;

  # Where `heph-clang` (Linux, below) finds clang's own headers, the C++ library
  # and the C library.
  linuxClangFlags = "-resource-dir ${pkgs.zig}/lib/zig --gcc-toolchain=${pkgs.stdenv.cc.cc} --sysroot=${lib.getDev pkgs.stdenv.cc.libc}";

  # What `lint` shows fuser's build script when it lints darwin from Linux:
  # the script only asks pkg-config whether macFUSE's `fuse` exists, and
  # nixpkgs' `macfuse-stubs` is darwin-only. No `Libs:`, since nothing links.
  darwinFusePc = pkgs.writeTextDir "fuse.pc" ''
    Name: fuse
    Description: macFUSE stand-in for linting aarch64-apple-darwin from Linux
    Version: 2.9.9
  '';

  # Paths `rsync-to` leaves behind: build state, caches and VCS metadata.
  rsyncExcludes = [
    ".heph/"
    ".heph3/"
    ".claude/"
    "**/.claude/"
    "target/"
    ".devenv/"
    ".git/"
  ];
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
    # suite depends on what the machine has. CI's macOS runner has no Go, and
    # every Go test there would be skipped without a failure. `gen-go-large`
    # uses this `go` too.
    #
    # A `gotool = "<version>"` workspace downloads its own hermetic SDK and is
    # unaffected by this; only the `host` toolchain reads it.
    #
    # Pinned to exactly 1.27.4, the same as `DEFAULT_GO_VERSION` and the repo's
    # own go.mod files. It has its own input (`nixpkgs-go` in devenv.yaml),
    # because moving the shell's nixpkgs re-resolves everything else.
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
    # `tools/protogen` reads `proto/` through `buf build`.
    pkgs.buf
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
    # `rust-objcopy`/`rust-strip`, which wrap the llvm-objcopy of the
    # `llvm-tools` component (below). The CI caller of `scripts/patch-slot.sh`
    # uses it to derive the stripped binary of the "std" release flavour. It
    # works on any target, which the host's binutils `strip` typically does not:
    # the Linux arm64 build cross-compiles on an amd64 runner (see the zigbuild
    # comment in `.github/workflows/heph.yml`). `zig objcopy`, which this shell
    # already has, does not do: its `--strip-all` reaches unimplemented code on
    # real release-profile output.
    pkgs.cargo-binutils
    # `scripts/patch-slot.sh` stamps the version/flavour slots with it. Pinned
    # here so that CI does not depend on the python of the runner image. The
    # local `e2e` runs the same patch (see `scripts.e2e`), and a machine without
    # an interpreter, such as a Mac with no Xcode CLT, could not stage artifacts.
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
    # ld64 is not used). It is Xcode's ld-prime when the machine has one, since
    # that links in half lld's time, and nix's lld otherwise. ld-prime is not
    # open source, so nix cannot pin it. `enterShell` picks which one.
    #
    # It makes every link to libfuse a weak one, so that whatever reaches
    # `fuser` starts on a machine without macFUSE. A `build.rs` cannot do that
    # for its dependents, nor for a cdylib crate's tests alone: the shipped
    # plugin would load libfuse too. The compiler passes a long command line in
    # a file (`@path`). kache does not key on this script: after a change to it,
    # a binary it stored earlier still comes back as it was.
    pkgs.lld
    (pkgs.writeShellScriptBin "ld64.heph" ''
      for arg in "$@"; do
        if [ "$arg" = -lfuse ] || { [[ $arg == @* ]] && ${pkgs.gnugrep}/bin/grep -qsw -e -lfuse "''${arg#@}"; }; then
          set -- "$@" -weak-lfuse
          break
        fi
      done
      exec "''${HEPH_DARWIN_LD:-ld64.lld}" "$@"
    '')
  ] ++ lib.optionals pkgs.stdenv.isLinux [
    pkgs.fuse3
    # `plugin-abi`'s `header_compiles` builds the C header for all three
    # targets, which takes one compiler with every backend: clang. The macOS
    # shell's C compiler is clang already; on Linux it is gcc, and `$HEPH_CLANG`
    # names the clang inside zig, which this shell has anyway (`pkgs.clang`
    # would add up to 830 MB). `zig clang` is the plain clang driver, unlike
    # `zig cc`, which knows neither `-fsyntax-only` nor these target names. It
    # finds no headers by itself: clang's own come from zig's `lib`, the C and
    # C++ libraries from the shell's gcc and glibc, never from the host. It only
    # checks code: nothing here links with it.
    (pkgs.writeShellScriptBin "heph-clang" ''
      exec zig clang ${linuxClangFlags} "$@"
    '')
    (pkgs.writeShellScriptBin "heph-clang++" ''
      exec zig clang --driver-mode=g++ ${linuxClangFlags} "$@"
    '')
    # The aarch64-linux dev linker (`.cargo/config.toml` names it for
    # `aarch64-unknown-linux-gnu`). rustc links x86_64 Linux with its bundled
    # lld, but aarch64 goes through the C compiler's GNU ld by default, which
    # makes the linux/arm64 test job's links about twice as slow. `-B` points
    # the compiler driver at nix's `ld.lld` rather than whatever is on PATH.
    # Release builds never see it: zigbuild sets the target's linker in the
    # environment, which wins over the config file.
    pkgs.lld
    (pkgs.writeShellScriptBin "heph-aarch64-linux-cc" ''
      exec cc -fuse-ld=lld -B${pkgs.lld}/bin "$@"
    '')
    # The C toolchain `lint` hands to build scripts when it lints
    # aarch64-apple-darwin from Linux (see `scripts.lint`). Compile only: zig
    # ships darwin's libc headers, not its frameworks, and nothing here links.
    (pkgs.writeShellScriptBin "heph-aarch64-darwin-cc" ''
      exec cargo-zigbuild zig cc -- -target aarch64-macos "$@"
    '')
    (pkgs.writeShellScriptBin "heph-aarch64-darwin-c++" ''
      exec cargo-zigbuild zig c++ -- -target aarch64-macos "$@"
    '')
    (pkgs.writeShellScriptBin "heph-aarch64-darwin-ar" ''
      exec cargo-zigbuild zig ar -- "$@"
    '')
  ];

  # Route every rustc invocation through kache, locally and in CI, which runs
  # inside this shell. sccache would not do: it cannot cache "crates that invoke
  # the system linker", which are `bin`, `dylib`, `cdylib` and `proc-macro`.
  # Those are the expensive crates of this workspace: the `heph` binary, the
  # plugin cdylibs, every proc-macro, and every test harness. kache caches all of
  # them.
  #
  # The name is `kache-rustc`, a symlink to `kache`, so that only rustc goes
  # through it. The `cc` crate also takes `RUSTC_WRAPPER` as its C compiler
  # wrapper when its file stem is a wrapper it knows, and `kache` is one. The C
  # of build scripts (aws-lc-sys, zstd-sys, onig_sys: ~490 objects) would then
  # be cached too, which is slower on CI: a warm run takes 37 minutes instead of
  # 30. Each object takes ~1s to fetch from R2 against ~0.1s to compile, the
  # fetches barely overlap, and they queue ahead of the Rust hits for the
  # daemon's download slots. kache only cares that argv[0] is not a compiler
  # name.
  #
  # No remote is configured here, so a local shell is a local-disk cache. The
  # daemon (`kache-engine daemon run`) coordinates local compiles too. The first
  # rustc through the wrapper starts one for the store if none is running. Even
  # cargo's `rustc -vV` probe does, so `cargo tree` is enough. The daemon
  # outlives the shell (idle shutdown is off by default) until
  # `kache daemon stop`. It is not required: a compile that cannot reach it
  # falls back to a local engine on the same store.
  #
  # CI points the same wrapper at R2 through a kache config file (see
  # `.github/actions/setup-nix`). To share CI's cache locally, write the same
  # `[cache.remote]` table, export `KACHE_S3_ACCESS_KEY` /
  # `KACHE_S3_SECRET_KEY`, and run `kache daemon restart`. The restart is needed
  # because the daemon owns every remote lookup and upload, and one already
  # running keeps the environment it started with.
  env.RUSTC_WRAPPER = "kache-rustc";

  # The clang that checks the plugin protocol's C header, and `$HEPH_CLANG++` for
  # C++. On Linux it is zig's; see `heph-clang` in `packages`.
  env.HEPH_CLANG = if pkgs.stdenv.isLinux then "heph-clang" else "clang";

  # Use the shell's Go, always. With the default (`auto`), a go.mod that asks for
  # a newer Go silently downloads that toolchain into the module cache. The Go
  # that a build runs with would then depend on the network and on the module.
  env.GOTOOLCHAIN = "local";

  # Cache linked `bin` and `--test` executables on macOS too, not just Linux.
  #
  # This is also kache's default. It is set explicitly because it has a cost on
  # macOS. A Mach-O binary carries only a *debug map* (`N_OSO` entries naming
  # each `.o` by path + mtime) rather than embedded DWARF. So a restored mac
  # binary points at object files that do not match, and LLDB shows function
  # names without file:line. Linux embeds DWARF in the binary and restores
  # losslessly.
  #
  # The release artifacts lose nothing, because they have no file:line on macOS
  # anyway. Cargo overrides rustc's macOS default to
  # `split-debuginfo = "unpacked"` for any profile with debug info (including
  # `[profile.release]`, which sets `debug = "line-tables-only"`). So the shipped
  # mac binary references `.o` files that stay on a CI runner. To fix that, a
  # release would have to ship a `.dSYM`. The only cost is for a debugger
  # attached to a mac binary restored from the local cache. Touch the crate and
  # rebuild to get a freshly linked one.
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
     # devenv defaults this on for Linux. Keep it off, because it breaks every
     # link and overrides the linkers that `.cargo/config.toml` picks:
     # - It exports NIX_LD_USE_RESPONSE_FILE=1 shell-wide. rust-overlay's
     #   `gcc-ld/ld.lld` is nixpkgs's ld-wrapper.sh with `@mktemp@`/`@rm@`
     #   left unsubstituted, and that variable makes it take the branch that
     #   uses them: "ld.lld: line 280: @mktemp@: command not found".
     # - It sets CARGO_TARGET_<host>_LINKER, which overrides the linker that
     #   `.cargo/config.toml` names for aarch64 Linux.
     clangLinker.enable = false;
   };

  # https://devenv.sh/processes/
  # processes.dev.exec = "${lib.getExe pkgs.watchexec} -n -- ls -la";

  # https://devenv.sh/services/
  # services.postgres.enable = true;

  # https://devenv.sh/scripts/
  # `gen` writes the code of the plugin protocol inside `crates/plugin-abi`, by
  # `tools/protogen`, which leaves a file that comes out the same alone.
  #
  # It works on the checkout it is run from: the cargo workspace around `$PWD`,
  # as `target-dir .` resolves it. `$DEVENV_ROOT` would be wrong, because it is
  # wherever the shell was started: an agent in a second worktree runs `gen` from
  # a shell started in the main checkout. A workspace without heph's
  # `proto/protocol` is refused. CI passes `--locked`, so that a stale
  # `Cargo.lock` is refused: CI's other jobs get theirs from the job that ran
  # this.
  # `tests/root/gen_script.rs` runs this text.
  scripts.gen.exec = ''
    set -euo pipefail
    root="$(cargo locate-project --workspace --message-format plain)"
    root="''${root%/Cargo.toml}"
    if [ ! -d "$root/proto/protocol" ]; then
      echo "gen: $root is not a heph checkout (no proto/protocol); run gen from inside one" >&2
      exit 1
    fi
    cd "$root"
    cargo run ''${CI:+--locked} -p protogen -- generate
  '';
  scripts.gen-go-large.exec = ''
    rm -rf $DEVENV_ROOT/example/go/large
    cd $DEVENV_ROOT/tools/gorepogen
    go run . -seed 42 -out $DEVENV_ROOT/example/go/large -module example.com/large -pkgs 500 -max-depth 7
    cd $DEVENV_ROOT/example/go/large && go mod tidy
  '';
  # Set up the example workspace end to end: regenerate the large go repo and
  # install the go plugin (cdylib + manifest) into ~/.heph/plugins/go via
  # `install-go-plugin`. example/.hephconfig2 loads it in-process over the
  # plugin protocol via `path: ~/.heph/plugins/go/plugin-go.json`.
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
  # The comment check, then three clippy passes over the workspace (default
  # features, `--all-features`, and `--no-default-features`), one over
  # `plugin-example`, and a fmt check of all hand-written crates
  # (qualityCrates).
  #
  # Do NOT shorten `--workspace --all-targets`. Without them, `Lint` can pass on
  # a commit that does not compile, while every `Test` job fails. For example, a
  # trait impl that misses a method inside `crates/engine`'s `mod tests` is
  # invisible to a run that never builds that target.
  #
  #   - Without `--workspace`: the repo root is itself a package (`heph`), so
  #     cargo's default selection is that package and *its dependency graph*.
  #     Two things fall outside it. Every member that the root binary does not
  #     depend on is never compiled: `plugin-go`, `plugin-gh`, the cdylibs,
  #     `plugin-sdk`, `testkit`, and the `e2e` crates. And no member's **test**
  #     targets are built, in the graph or out. (A member lib that *is* in the
  #     graph does get linted, because cargo passes that package's `[lints]` to
  #     rustc regardless of primary status.)
  #   - Without `--all-targets`: `#[cfg(test)]` modules, `tests/`, `benches/`
  #     and `examples/` are skipped. Most of this repo's test code lives in
  #     `#[cfg(test)] mod tests` inside member crates.
  #
  # The `--all-features` pass adds almost no coverage: it recompiles nothing
  # after the default pass, and takes about 2s. Only a few members declare
  # features, and `--workspace` already unifies every one of them on: the root's
  # default pulls `sandboxfuse/fuse-sandbox`. The pass is there for a future
  # feature that nothing else references. The pass that does add coverage is
  # `--no-default-features`.
  #
  # A bare `cargo clippy` here can pass while CI fails, and vice versa. For a
  # faster local loop, narrow with `-p <crate>`, never by dropping
  # `--workspace`.
  #
  # `tests/root/lint_gate.rs` asserts that these flags are here, and that every
  # workspace member inherits `[workspace.lints]`. A member that does not is
  # linted with stock clippy only, and nothing reports it.
  #
  # The third pass covers `fuse-sandbox` **off**. `--workspace
  # --no-default-features` alone does not turn the feature off: `crates/e2e`,
  # `crates/plugingo-e2e` and `crates/testkit` depend on the root `heph` package
  # with default features on, and cargo unifies features across the whole
  # selection. So the pass excludes them. To check it, put an `indexing_slicing`
  # error into `crates/sandboxfuse/src/stub.rs`, which is compiled *only* when
  # the feature is off. Without the excludes the pass exits 0, with them 101.
  #
  # A new member with `heph = { path = ".." }` would switch the feature back on,
  # and the pass would still succeed while it lints the wrong code. So the script
  # *asserts* that the feature is off before it lints. `cargo tree -i` exits
  # non-zero when the package is absent from the resolved graph, which is the
  # state we want.
  #
  # Known gaps:
  #   - `--all-targets` does not include doctests.
  #   - `cargo test --no-default-features` is not run, so the code for the
  #     feature off is compiled and linted, but never executed.
  #     `crates/sandboxfuse`'s `fuse_sandbox_is_a_default_feature` asserts that
  #     the feature *is* on, so a test job would need that test split by
  #     `#[cfg]` first.
  #   - CI lints all three supported platforms, one Lint job each, so an
  #     `#[expect(clippy::…)]` that is unfulfilled only on
  #     `aarch64-unknown-linux-gnu` is caught there.
  #   - `Lint darwin/arm64` runs on Linux, so a proc-macro's or a build
  #     script's own macOS-only code (they compile for the host) is linted only
  #     by a `lint` run on a Mac.
  #
  # `HEPH_LINT_TARGET` names the target triple to lint; unset, it is the host.
  # CI sets it in every Lint job. The only cross lint supported is
  # aarch64-apple-darwin from Linux: clippy never links, so all it needs beyond
  # rustc's darwin std is a C compiler for the build scripts (aws-lc-sys, ring,
  # zstd-sys, …), which zig provides. Any other mismatch is an error, never a
  # silent lint of the host.
  #
  # The selection flags are written out in both scripts, `lint` and `fix`. Only
  # the excludes of the feature-off passes come from `clippyExcludeNames`
  # (`${clippyExcludes}`). `tests/root/lint_gate.rs` reads this file to check the
  # flags, and puts the names from the list in place of that interpolation first.
  # Otherwise it would check the text of the interpolation and not the flags.
  scripts.lint.exec = ''
    set -euo pipefail
    # First, because it takes seconds and the rest takes minutes. It must also
    # come before the target of a cross lint is set, since it runs on the host.
    echo '> comments'
    cargo run --quiet --locked -p comment-check
    host="$(rustc -vV | sed -n 's/^host: //p')"
    target="''${HEPH_LINT_TARGET:-$host}"
    if [ "$target" != "$host" ]; then
      case "$host:$target" in
        *-linux-gnu:aarch64-apple-darwin) ;;
        *)
          echo "error: lint cannot target '$target' from '$host'; the only cross lint is aarch64-apple-darwin from Linux" >&2
          exit 1
          ;;
      esac
      export CARGO_BUILD_TARGET="$target"
      export CC_aarch64_apple_darwin=heph-aarch64-darwin-cc
      export CXX_aarch64_apple_darwin=heph-aarch64-darwin-c++
      export AR_aarch64_apple_darwin=heph-aarch64-darwin-ar
      # Read by the cc crate, which otherwise asks `xcrun`.
      export MACOSX_DEPLOYMENT_TARGET=11.0
      # Only the stand-in is visible, so no build script finds a Linux library.
      export PKG_CONFIG_ALLOW_CROSS_aarch64_apple_darwin=1
      export PKG_CONFIG_PATH_aarch64_apple_darwin=${darwinFusePc}
      export PKG_CONFIG_LIBDIR_aarch64_apple_darwin=${darwinFusePc}
    fi
    echo "> lint $target (on $host)"
    echo '> clippy'
    cargo clippy --workspace --all-targets --locked -- -D warnings
    echo '> clippy --all-features'
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
    # Assert that the feature is off before linting. A *successful*
    # `cargo tree -i fuser` means `fuser` is still in the resolved graph, so
    # the pass below would lint the code for fuse-sandbox on. Only the text "did
    # not match any packages" means that it is absent. The exit code is not
    # enough: *any* cargo failure (an ambiguous `fuser` after a transitive
    # version bump, a resolver error) would then read as "feature off", and the
    # wrong code would be linted without an error.
    #
    # The pass needs cargo's per-selection resolve: a local shell resolves
    # features for the whole workspace (see `enterShell`), so the excluded
    # members' default features would turn fuse-sandbox back on.
    unset __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS CARGO_UNSTABLE_FEATURE_UNIFICATION CARGO_RESOLVER_FEATURE_UNIFICATION
    echo '> checking --no-default-features really disables fuse-sandbox'
    if fuser_tree=$(cargo tree --workspace ${clippyExcludes} --no-default-features --locked -i fuser 2>&1); then
      echo "error: --no-default-features left 'fuser' in the dependency graph, so the pass below would lint the fuse-sandbox=on arm and the feature-off code is still covered by nothing." >&2
      echo "       Some selected package pulls the root 'heph' package (or 'sandboxfuse') with default features on; add it to 'clippyExcludeNames' in devenv.nix." >&2
      printf '%s\n' "$fuser_tree" >&2
      exit 1
    elif ! printf '%s' "$fuser_tree" | grep -q 'did not match any packages'; then
      echo "error: cargo tree failed for a reason other than 'fuser' being absent, so this check proved nothing:" >&2
      printf '%s\n' "$fuser_tree" >&2
      exit 1
    fi
    # Check that `fuser` is in the graph with the feature on. If it left the
    # graph for another reason (a rename, or another FUSE backend), the check
    # above would always pass and prove nothing.
    if ! cargo tree --workspace --locked -i fuser >/dev/null 2>&1; then
      echo "error: 'fuser' is not in the graph even with fuse-sandbox on, so the check above cannot tell 'feature off' from 'package gone'. Point this probe at whatever the feature now pulls in." >&2
      exit 1
    fi
    echo '> clippy --no-default-features'
    cargo clippy --workspace ${clippyExcludes} --all-targets --no-default-features --locked -- -D warnings
    # Built as a plugin author builds it, without the feature `in-tree`, which the
    # `unset` above keeps off. Only this pass sees the types of the SDK as
    # `#[non_exhaustive]`.
    echo '> clippy plugin-example'
    cargo clippy -p plugin-example --locked -- -D warnings
    echo '> fmt'
    cargo fmt --check ${qualityCrates}
  '';
  # Applies the fixes for what `lint` reports, so it must select the same code. A
  # `fix` that only reached the root package would leave the lints of the other
  # members with no automated fix. `clippy --fix` rather than `cargo fix`: it applies
  # clippy's machine-applicable suggestions as well as rustc's, and clippy's are
  # what `lint` fails on. The `--no-default-features` line carries the same
  # exclusions for the same reason as in `lint`; without it CI reports a lint in
  # `stub.rs` that `fix` cannot reach. `tests/root/lint_gate.rs` asserts the two
  # scripts select the same code.
  scripts.fix.exec = ''
    set -euo pipefail
    cargo clippy --fix --workspace --all-targets --allow-dirty --allow-staged
    # Per-selection resolve for the feature-off pass, as in `lint`.
    unset __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS CARGO_UNSTABLE_FEATURE_UNIFICATION CARGO_RESOLVER_FEATURE_UNIFICATION
    cargo clippy --fix --workspace ${clippyExcludes} --all-targets --no-default-features --allow-dirty --allow-staged
    cargo fmt ${qualityCrates}
  '';
  # Test everything, with default features.
  # `bin-e2e` is excluded on purpose: it drives *shipped artifacts*, not this
  # source tree, and has no meaning without a staged dist. Run it with `e2e`.
  #
  # Both calls run and every failure is reported: `--no-fail-fast` inside each,
  # and no `&&` between them, with the script exiting non-zero if either
  # failed. Otherwise a single unrelated failure (a Docker test on a machine
  # with the daemon down) hides everything after it and costs a second full run.
  #
  # `cargo nextest run` schedules every test binary at once and runs each test
  # in its own process, but it does not run doctests. `cargo test --doc` runs
  # those. CI selects the nextest profile with
  # `NEXTEST_PROFILE=ci` (`.config/nextest.toml`: a per-test timeout, no
  # retries).
  #
  # `TST_SCOPE` replaces the package selection, `--workspace --exclude bin-e2e`
  # by default. CI uses it to run the workspace minus `plugingo-e2e`, which runs
  # sharded on its own; locally, e.g. `TST_SCOPE='-p engine -p proc -p e2e' tst`.
  #
  # Extra args pass through to both calls, so only a test-name filter and
  # `-- --exact|--skip|--ignored|--include-ignored|--nocapture` make sense
  # (`--test x` would fail the doctest call, and nextest rejects
  # `-- --test-threads=N`; use `-j N` before the filter). With args, a run that
  # matches no test only warns (`--no-tests=warn`); a bare `tst` that runs no
  # test at all fails (`--no-tests=fail`).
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
    exit "$rc"
  '';

  # Binary end-to-end suite: black-box tests against the artifacts CI publishes
  # (the `heph` binary + the plugin cdylibs), plus one test-only cdylib the
  # build job uploads but never publishes (`plugin-entrypoint-test-cdylib`,
  # staged as `test-entrypoint-plugin.<ext>`). The one script serves local runs
  # and CI. The only difference is where the artifacts come from:
  #
  #   e2e                      # build them from this tree (local default)
  #   HEPH_E2E_FROM=dist e2e   # use an already-downloaded set (CI)
  #
  # Both branches produce the same layout, so the tests cannot tell which one
  # ran. Extra args pass through to cargo test (e.g.
  # `e2e --test tui_pty -- --nocapture`).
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

    # Stage into a directory unique to THIS run. Two `e2e` runs in the *same*
    # worktree (another terminal, or a re-run started before the first finished)
    # would collide on a fixed path. The second would `rm -rf` the binaries that
    # the first still runs tests against, and an unrelated test would fail.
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
      cp "$src/heph_''${os}_''${arch}" "$dist/heph"
      ${e2eLines "\n  " (c: ''cp "$src/${c.staged}_''${os}_''${arch}.$ext" "$dist/${c.staged}.$ext"'')}
    else
      # Local: build the same artifacts the build job builds, the same way. It is
      # one invocation so that cargo overlaps their LTO phases (see heph.yml).
      # The test-only entrypoint cdylib is included: the build job builds it too,
      # and uploads it unpublished. The local shell's workspace-wide feature
      # unification (see `enterShell`) is off, as it is in the build job.
      env -u __CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS -u CARGO_UNSTABLE_FEATURE_UNIFICATION -u CARGO_RESOLVER_FEATURE_UNIFICATION \
        cargo build --release --locked --bin heph --lib -p heph \
          ${e2eLines " \\\n      " (c: "-p ${c.crate}")}
      out="$target/release"

      # cargo's build lock covers the build but not the gap between it and the
      # copy below. A second build in *this* worktree (another terminal, an
      # editor's check-on-save, a rust-analyzer run) can land in that gap and
      # give this run different bytes, and every assertion could still pass.
      # Fingerprint the artifacts around the copy, so that this run fails instead
      # of testing the wrong binary.
      # The syntax follows which `stat` is on PATH, not `$os`: the devenv shell
      # puts GNU coreutils ahead of /usr/bin on macOS too, and GNU stat rejects
      # the BSD syntax (its `-f` means "filesystem").
      fingerprint() {
        stat -c '%i %s %Y' "$@" 2>/dev/null || stat -f '%i %z %m' "$@"
      }
      before="$(fingerprint "$out/heph" \
        ${e2eLines " \\\n    " (c: ''"$out/${c.lib}.$ext"'')})"

      cp "$out/heph" "$dist/heph"
      ${e2eLines "\n  " (c: ''cp "$out/${c.lib}.$ext" "$dist/${c.staged}.$ext"'')}

      after="$(fingerprint "$out/heph" \
        ${e2eLines " \\\n    " (c: ''"$out/${c.lib}.$ext"'')})"
      if [ "$before" != "$after" ]; then
        echo "e2e: $out changed while staging — another build in this" >&2
        echo "e2e: worktree raced this one. Re-run." >&2
        exit 1
      fi

      if [ "$os" = "darwin" ]; then
        # Same post-processing the shipped macOS artifacts get, so a local run
        # tests the same bytes CI would publish.
        for f in "$dist/heph" \
          ${e2eLines " \\\n      " (c: ''"$dist/${c.staged}.$ext"'')}; do
          bash "$DEVENV_ROOT/scripts/macos-portable.sh" "$f"
        done
      fi

      # Stamp the version slot, for the same reason as the macOS step above:
      # the shipped artifacts get this patch (see the `build` job in
      # .github/workflows/heph.yml), so a local run must too. The version is not
      # compiled in, so without this a locally staged binary reports
      # `v0.0.0-dev`. `crates/bin-e2e` asserts that a shipped artifact never
      # reports that version, and would fail locally while it passes in CI.
      #
      # This runs after macos-portable.sh. Both re-sign, and this one must sign
      # last, or the signature covers the bytes from before the patch.
      version="$(bash "$DEVENV_ROOT/.github/workflows/version.sh")"
      for f in "$dist/heph" \
        ${e2eLines " \\\n    " (c: ''"$dist/${c.staged}.$ext"'')}; do
        bash "$DEVENV_ROOT/scripts/patch-slot.sh" "$f" "version=$version"
      done
    fi

    # download-artifact does not preserve the executable bit.
    chmod +x "$dist/heph"

    export HEPH_E2E_DIST="$dist"
    # --no-fail-fast: each test file is a separate binary, and cargo stops at the
    # first one that fails. A CI run that spends 20 minutes building artifacts
    # should report every failure, not just the first.
    cargo test --locked -p bin-e2e --no-fail-fast "''${@}"
  '';

  # Prints cargo's target directory for *this checkout*.
  #
  # Without an argument it answers for `$DEVENV_ROOT`, not `$PWD`. The caller
  # wants the heph it built, and heph is a build tool that you run against some
  # other project: `cd ~/someproject && run-release build //...`. Outside a cargo
  # workspace, resolving from `$PWD` would fail. Inside one, it would silently
  # give *that* project's `target/`, and the caller would look for heph there.
  #
  # It uses `locate-project` rather than a bare `$DEVENV_ROOT/target`, so that
  # the answer comes from cargo. That resolves no dependencies, so it is cheap.
  #
  # A script that has just run `cargo build` passes `.`: it built the
  # workspace it was run from, and its artifacts are in *that* target dir. The
  # shell's `$DEVENV_ROOT` is wherever it was started, which in another
  # worktree is the wrong checkout. `e2e` would then build the worktree, but
  # test the main checkout's stale binaries, and pass.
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

  scripts.rsync-to.exec = ''cd $DEVENV_ROOT && rsync -avz ${
    lib.concatMapStringsSep " " (e: "--exclude='${e}'") rsyncExcludes
  } $DEVENV_ROOT/ "''${@}"'';

  scripts.install-dev.exec = ''
    sed "s|<HEPH_SRC_ROOT>|$(pwd)|g" < $DEVENV_ROOT/scripts/dev.sh > /tmp/heph
    chmod +x /tmp/heph
    mkdir -p $(dirname "${binLocation}")
    mv /tmp/heph "${binLocation}"
  '';

  # `install-go-plugin`, `install-gh-plugin`, …: one per entry of `plugins`,
  # all from `installPlugin`. Merged in through `imports` because `scripts` is
  # also set attribute by attribute in this file, and a Nix attrset cannot mix
  # `scripts.<name> = …` with `scripts = <expression>`.
  imports = [ { scripts = installPluginScripts; } ];

  # The counterpart to every `install-<name>-plugin` above. Instead of building a
  # cdylib from this tree, it installs the plugin manifests published with the
  # *installed* binary, which is the release that `heph version` reports.
  #
  # Build from source while you develop a plugin. Use this to run an installed
  # `heph`, for example in the `example/` workspace, whose `.hephconfig2` names
  # the go, devenv and oci plugins by path. A plugin built from this tree can use
  # features that the installed `heph` does not know. `heph` then runs it without
  # them, or refuses the plugin if it requires them (docs/PLUGIN_PROTOCOL.md).
  #
  # It installs every plugin that the release published. There is no list here,
  # so a new plugin needs no change. A released manifest names its cdylibs
  # by urls relative to itself, so the one this host selects (the `.zst`) is
  # downloaded beside the installed manifest, verified against its checksum;
  # heph copies it into its plugin store on first load.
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
    # Replace the file atomically, with a new inode. If the binary is overwritten
    # in place, macOS keeps the previous code signature for that path and
    # SIGKILLs the next run.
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
      # launching. The shipped CI artifact gets the same treatment.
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
  # Do not export `CARGO_TARGET_DIR` here. One target dir for every worktree is a
  # race between concurrent builds: `scripts.e2e` could pick up another branch's
  # binary with every assertion still passing. It is not needed either, because
  # kache already compiles dependencies once for all worktrees. kache keys on
  # content, shares across worktrees *and* machines through R2, and on a
  # copy-on-write filesystem (APFS, btrfs, XFS-with-reflink) a restored
  # `target/` costs almost no additional disk. Scripts locate the target dir with
  # `target-dir`, which asks cargo.
  #
  # `ld64.heph` (above) execs `$HEPH_DARWIN_LD`. Resolving ld-prime costs an
  # `xcrun` and an `ld -v`, about 40ms, which is a tenth of a debug link. So it
  # is done once per shell, not once per link.
  #
  # A local mac shell packs debug builds' debug info into a `.dSYM` per binary
  # (`split-debuginfo = "packed"`). Cargo's macOS default, `unpacked`, leaves
  # the binary's object files beside it in `build/<pkg>/<hash>/out/` for its
  # debug map, and nothing ever deletes them. Every incremental session gives its
  # codegen units new names, so each edit of a crate adds a new set, and one
  # worktree can hold several GB of them. Packed, rustc runs `dsymutil`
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
  # command selects. By default, stable cargo unifies a dependency's features
  # only across the selected packages. `cargo test -p engine`,
  # `cargo test -p e2e` and `cargo clippy --workspace` would then each build their
  # own copy of every shared crate, and each new `-p` set would add another: 21
  # copies of `engine` in one worktree's `target/` after a day. With this, every
  # test build shares one copy per crate. Separate copies remain for a plain
  # `cargo build` (no dev-dependency features), for check and build, and for each
  # profile.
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
