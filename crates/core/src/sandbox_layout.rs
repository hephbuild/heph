//! The names of the directories a sandbox is made of under heph's home, in
//! one place: the engine lays sandboxes out with them, and the renderers
//! read them back to show a sandbox path as `<heph sandbox>`. Two copies of
//! the layout are how a renamed directory would leave screens showing the
//! raw path again.
//!
//! * a build's sandbox: `<home>/sandbox/<pkg…>/__target_<name>[_<hash>]`;
//! * an invocation's: `<home>/sandbox/<pkg…>/__invoke/<name>/<id>`;
//! * either, redirected through FUSE: the same `<pkg…>/…` under
//!   `<home>/sandboxfuse<pid>/lower` (where the run reads and writes) or
//!   `…/upper` (its backing directory).

/// `<home>/sandbox`: every plain sandbox lives under it.
pub const SANDBOX_DIR: &str = "sandbox";
/// `<home>/sandboxfuse<pid>`: one process's FUSE mount and backing directory.
pub const SANDBOXFUSE_PREFIX: &str = "sandboxfuse";
/// The FUSE mount point under [`SANDBOXFUSE_PREFIX`]`<pid>`.
pub const SANDBOXFUSE_LOWER: &str = "lower";
/// The FUSE mount's backing directory under [`SANDBOXFUSE_PREFIX`]`<pid>`.
pub const SANDBOXFUSE_UPPER: &str = "upper";
/// The directory component every invocation sandbox lives under, inside its
/// package's sandbox dir.
pub const INVOKE_DIR: &str = "__invoke";
/// The prefix of a build's per-address sandbox (`__target_<name>`).
pub const BUILD_SANDBOX_PREFIX: &str = "__target_";
