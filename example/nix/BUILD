# A tool from nixpkgs, and a target that uses it. See docs/plugins/nix.md.
#
# Requires `nix` on PATH (any version with `nix build` / flakes).
#
# `nixpkgs` pins a full commit, so every machine gets the same ripgrep, and one
# that finds `check` in the remote cache does not run nix at all. A branch such
# as `nixos-unstable` works too, but then nix runs on every machine. To move the
# pin, take the `Revision` that this prints:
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
    # Multi-output tool targets (one Output per program) are referenced
    # directly — pluginexec symlinks each program file into the bin dir on
    # PATH. Pick a single program with `|<name>` if needed.
    tools = nix_tools,
    run = ["rg --version > $OUT"],
    out = "check.txt",
)
