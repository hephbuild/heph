# The clang that runs the C programs of the `C layer` jobs on Linux, with the
# sanitizers' runtimes, and the LLVM tools that turn their addresses into lines.
# macOS uses Apple's instead (see `run.sh`).
#
# `$HEPH_CLANG` of the devenv shell can't stand in: it is zig's, which checks
# code and links nothing. This one stays out of that shell because it would add
# up to 830 MB to it.
#
# Same nixpkgs as `nightly.nix`, pinned by `devenv.lock`.
{ system ? builtins.currentSystem }:

let
  lock = builtins.fromJSON (builtins.readFile ../../devenv.lock);
  node = name: lock.nodes.${name};
  input = from: name: (node from).inputs.${name};
  locked = (node (input (input "root" "nixpkgs") "nixpkgs-src")).locked;
  pkgs = import
    (builtins.fetchTarball {
      url = "https://github.com/${locked.owner}/${locked.repo}/archive/${locked.rev}.tar.gz";
      sha256 = locked.narHash;
    })
    { inherit system; };
in
{
  inherit (pkgs.llvmPackages) clang llvm;
}
