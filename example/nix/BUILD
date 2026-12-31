# A tool from nixpkgs, and a target that uses it. See docs/plugins/nix.md.
#
# It needs `nix` on PATH, in any version that has `nix build` and flakes.
#
# `nixpkgs` names a full commit, so every machine gets the same ripgrep. A machine
# that finds `check` in the remote cache does not run nix at all. A branch such as
# `nixos-unstable` works too, but then nix runs on every machine. To move to a newer
# commit, use the `Revision` that this command prints:
#
#   nix flake metadata github:NixOS/nixpkgs/nixos-unstable

nix_tools = target(
    name = "nix_tools",
    driver = "nix",
    nixpkgs = "github:NixOS/nixpkgs/b6018f87da91d19d0ab4cf979885689b469cdd41",
    packages = ["pkgs.ripgrep"],
    programs = ["rg"],
)

target(
    name = "check",
    driver = "bash",
    # `nix_tools` has one output per program, and heph puts every one of them on
    # PATH. To take only one program, name it: `//nix:nix_tools|rg`.
    tools = nix_tools,
    run = ["rg --version > $OUT"],
    out = "check.txt",
)
