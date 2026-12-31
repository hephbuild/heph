# The checks of the C layer

The C layer is the lowest layer of the plugin interface. It is the tables of functions in
`crates/plugin-abi/include/heph_plugin.h`, through which heph and a plugin call each other. This directory
tests that neither side touches memory that it may not touch, leaks memory, or has a data race. It also
tests that a heph and a plugin still work together when one has an older header and the other a newer one.

It needs its own tools, because an ordinary test does not see those errors: the program continues, and the
test passes. Sanitizers and Miri see them. They need another compiler (a clang with its runtimes, a nightly
Rust), which is not in the devenv shell.

| What | |
|---|---|
| `run.sh` | runs everything here, by hand and in CI (the `C layer` jobs). Its header says how |
| `c/run/` | the C and C++ programs that run under the sanitizers. Each passes by exiting 0 |
| `c/growth/`, `rs/growth/`, `c/heph_plugin_2.h` | either side of a connection, in C and in Rust, built with today's header or with `heph_plugin_2.h`: the header as a later heph may have it, with functions added to its tables |
| `c/layout.c`, `rs/reader.rs`, `rs/guard.rs` | the layout of the header's types on every target, and a reader of tables that end where nothing can be read. The tests in `crates/plugin-abi/src/capi` build them |
| `planted/` | one deliberate error for each checker. `run.sh` first has to catch it, since a checker that is off finds nothing either |
| `clang.nix`, `nightly.nix` | the pinned clang (Linux only; macOS has Apple's) and the pinned nightly Rust |
