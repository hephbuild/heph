# The nightly Rust toolchain of the `C layer` job: Miri, and `rust-src` for the
# standard library the thread checker has to rebuild.
#
# In a shell of its own, on purpose: `nix shell --file tools/c-layer/nightly.nix`,
# from inside the devenv shell. Never import it from `devenv.nix`: neither the
# default shell nor any build of heph may see a nightly compiler.
#
# Same source as the stable toolchain: the `rust-overlay` that `devenv.lock`
# pins, which carries the hash of every component of every nightly up to its
# own date. So the date below is the whole pin, and a date newer than the
# locked overlay needs `devenv update rust-overlay` first.
#
# Moving the date: not every nightly has Miri. One without it fails here, at
# evaluation, and names the component.
{ system ? builtins.currentSystem }:

let
  date = "2026-11-19";

  lock = builtins.fromJSON (builtins.readFile ../../devenv.lock);
  node = name: lock.nodes.${name};
  input = from: name: (node from).inputs.${name};
  fetch = name:
    let locked = (node name).locked;
    in builtins.fetchTarball {
      url = "https://github.com/${locked.owner}/${locked.repo}/archive/${locked.rev}.tar.gz";
      sha256 = locked.narHash;
    };

  # The upstream nixpkgs under devenv's fork, as `.github/actions/setup-nix`
  # does: the fork patches its source while it evaluates, which takes 23s.
  pkgs = import (fetch (input (input "root" "nixpkgs") "nixpkgs-src")) {
    inherit system;
    overlays = [ (import (fetch (input "root" "rust-overlay"))) ];
  };
in
pkgs.rust-bin.nightly.${date}.minimal.override {
  extensions = [ "miri" "rust-src" ];
}
