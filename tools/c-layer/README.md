# The checks of the C layer

The C layer is the bottom of the plugin interface: the tables of functions in
`crates/plugin-abi/include/heph_plugin.h`, which heph and a plugin call each other through. This directory
tests that neither side touches memory that it may not, leaks, or races, and that a heph and a plugin
built with an older and a newer header still work together.

It needs tools of its own because an ordinary test does not see those errors: the program goes on, and
passes. Sanitizers and Miri see them. They need another compiler (a clang with its runtimes, a nightly
Rust), which is kept out of the devenv shell.

| What | |
|---|---|
| `run.sh` | runs everything here, by hand and in CI (the `C layer` jobs). Its header says how |
| `c/run/` | the C and C++ programs that run under the sanitizers. Each passes by exiting 0 |
| `c/growth/`, `rs/growth/`, `c/heph_plugin_2.h` | either side of a connection, in C and in Rust, built with today's header or with `heph_plugin_2.h`: the header as a later heph may have it, with functions added to its tables |
| `c/layout.c`, `rs/reader.rs`, `rs/guard.rs` | the layout of the header's types on every target, and a reader of tables that end where nothing can be read. The tests in `crates/plugin-abi/src/capi` build them |
| `planted/` | one deliberate error for each checker. `run.sh` first has to catch it, since a checker that is off finds nothing either |
| `clang.nix`, `nightly.nix` | the pinned clang (Linux only; macOS has Apple's) and the pinned nightly Rust |
