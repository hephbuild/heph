//! A plugin's own files: the address of one as a target ([`plugin_file`]),
//! and an asset read in process ([`PluginTree`], what `ctx.asset` returns).
//!
//! # What a native plugin must do for the cache
//!
//! The engine cannot see what a native plugin does with a file that it reads in
//! process. So the plugin must keep these rules itself, and only a review checks
//! them:
//!
//! - **Give a file that a target's subprocess needs as a dep or a tool**, by its
//!   [`plugin_file`] address, never as a path from a [`PluginTree`]. The engine
//!   then stages it at a sandbox-relative path and keys it by its hashout. A
//!   store path in argv or env would make keys differ between machines, or
//!   outputs irreproducible.
//! - **Fold an asset that is read in process, and that changes what a target
//!   produces, into that target's def hash.** Fold the [`FileDigest`] of every
//!   file that is read, or the [`PluginTree::digest_of`] of a directory that is
//!   listed. This holds for stored and for `local` assets. [`PluginTree`] pins
//!   the digests of a `local` asset for the process: after an edit, a read fails
//!   and does not build under the old key.
//! - **Run a binary of an asset through `crates/execrunner`**
//!   ([`crate::foreground`] and the managed driver's spawn). Its store path must
//!   not reach a hash, a hashed argv or an output.
//! - **Keep absolute paths out of every hash and output.** [`PluginTree::root`]
//!   and the paths under it are absolute and differ between machines. The engine
//!   does not check this.

use anyhow::Context as _;
use hmodel::htaddr::Addr;

pub use host_api::{FileDigest, PluginTree, VerifiedFile};

/// The name that the host loaded the plugin under. It is recorded at create, and
/// is `None` before. One library can be several plugins: this is the name of the
/// one that the calling code works for.
pub fn plugin_name() -> Option<String> {
    crate::serve::plugin_name()
}

/// The address of this plugin's file `path` (`<asset>` or
/// `<asset>/<relpath>`): `//@heph/plugin/<plugin>:file@path="<path>"`, the
/// address `heph.plugin.file(path)` gives a Starlark plugin. Make it a dep or a
/// tool of the targets that a driver produces. The engine fetches the asset when
/// it stages a consumer. This function fetches nothing and does not call the
/// host.
///
/// Call it from create or later, because the plugin's name is recorded at
/// create. It checks the path against the plugin-path grammar. Whether the asset
/// exists is checked when the address resolves.
pub fn plugin_file(path: &str) -> anyhow::Result<Addr> {
    let plugin = plugin_name().with_context(|| {
        format!(
            "plugin_file({path:?}): the plugin's name is recorded when the host creates it; \
             call it from create or later"
        )
    })?;
    plugin_file_in(&plugin, path)
}

/// [`plugin_file`] for a named plugin: for an in-process plugin, which has no
/// create to record its name.
pub fn plugin_file_in(plugin: &str, path: &str) -> anyhow::Result<Addr> {
    hmodel::plugin_path::PluginPath::parse(path)
        .map_err(|err| anyhow::anyhow!("plugin {plugin} has no file {path:?}: {err}"))?;
    Ok(hmodel::htaddr::plugin_file_addr(plugin, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `plugin_file_in` builds the same address as `heph.plugin.file`, with no
    /// call into the host. It refuses a path outside the plugin-path grammar.
    /// The tests of `plugin-runtime` check, with a library, that `plugin_file`
    /// uses the plugin's own name.
    #[test]
    fn heph_plugin_file_address() {
        let want =
            hmodel::htaddr::parse_addr(r#"//@heph/plugin/node:file@path="src/scripts/build.sh""#)
                .expect("addr");
        assert_eq!(
            plugin_file_in("node", "src/scripts/build.sh").expect("in"),
            want
        );
        for bad in ["", "/abs", "src/../x", "Src/x", "src//x"] {
            let err = format!("{:#}", plugin_file_in("node", bad).expect_err(bad));
            assert!(
                err.starts_with(&format!("plugin node has no file {bad:?}: ")),
                "{bad}: {err}"
            );
        }
        let err = format!("{:#}", plugin_file("src/x").expect_err("before create"));
        assert!(err.contains("call it from create or later"), "{err}");
    }
}
