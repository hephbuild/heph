//! What the tests and the Rust plugins agree on. `plugin.c` has the same numbers.

/// `call`, on the root → how often this was called in this library, on whatever
/// connection.
pub const COUNT: u32 = 1;
/// `start`, on either root → `<name> heard <what heph's own ASK answered>`.
pub const ASK: u32 = 2;
/// `start`, on the root → a greeter.
pub const GREETER: u32 = 3;
/// `start`, on a greeter → `hello <request>`.
pub const GREET: u32 = 4;
/// `start`, on the root. Panics.
pub const PANIC: u32 = 5;
