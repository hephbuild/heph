//! What the program is told to do: its one argument, and the ops of its objects.

/// Serves a connection on its stdin and stdout.
pub const SERVE: &str = "serve";
/// The same, but it says something on its stdout first.
pub const GREET: &str = "greet";
/// Reads heph's hello and all that follows, and never answers.
pub const SILENT: &str = "silent";

/// Answers with the request.
pub const ECHO: u32 = 1;
/// A new object.
pub const NEW: u32 = 2;
/// How many objects there are, as text. The root is one.
pub const COUNT: u32 = 3;
/// From its future: calls `ECHO` of heph, and waits for it right there.
pub const CALL_BACK: u32 = 4;
/// Never comes back.
pub const STUCK: u32 = 5;
/// Writes the first bytes of a frame, and then never comes back.
pub const HALF: u32 = 6;
/// Ends the program.
pub const EXIT: u32 = 7;
/// Prints the request to stdout, as a library might.
pub const PRINT: u32 = 8;

/// What the program says on its stderr once `STUCK` or `HALF` is where it stays.
pub const HERE: &str = "here";
