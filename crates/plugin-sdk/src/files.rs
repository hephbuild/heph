//! A plugin's own files: the address of one as a target ([`plugin_file`]),
//! and an asset read in process ([`PluginTree`], what `ctx.asset` returns).
//!
//! # What a native plugin owes the cache (I7, I22)
//!
//! The engine cannot see what a native plugin does with a file it reads in
//! process, so these duties are the plugin's, and review checks them:
//!
//! - **A file a target's subprocess needs goes as a dep or a tool**, by its
//!   [`plugin_file`] address, never as a path from a [`PluginTree`]. It is then
//!   staged at a sandbox-relative path and keyed by its hashout; a store path
//!   in argv or env would make keys per-machine or outputs irreproducible.
//! - **An asset read in process that shapes what a target produces** is folded
//!   into that target's def hash: for a stored asset, every file read's
//!   [`FileDigest`] (or the [`PluginTree::digest_of`] of a directory listed);
//!   for a `local` asset the same, which [`PluginTree`] pins for the process,
//!   so an edit after the first digest fails the read instead of building
//!   under the old key.
//! - **A binary run from an asset goes through `crates/execrunner`**
//!   ([`crate::foreground`] and the managed driver's spawn), and its store path
//!   reaches no hash, no hashed argv and no output.
//! - **No absolute path leaks (I7).** [`PluginTree::root`] and the paths under
//!   it are absolute and per-machine: a native plugin holds them, so keeping
//!   them out of every hash and output is its duty, not the engine's.

use anyhow::Context as _;
use hmodel::htaddr::Addr;

pub use host_api::{FileDigest, PluginTree, VerifiedFile};

/// The name the host loaded the plugin under, recorded at create; `None`
/// before create. One library can be several plugins: it is the one that the
/// code running here works for.
pub fn plugin_name() -> Option<String> {
    crate::serve::plugin_name()
}

/// The address of this plugin's file `path` (`<asset>` or
/// `<asset>/<relpath>`): `//@heph/plugin/<plugin>:file@path="<path>"`, the
/// address `heph.plugin.file(path)` gives a Starlark plugin. Mark it as a
/// dep or tool of the targets a driver produces; the engine fetches the asset
/// when a consumer is staged. Nothing is fetched or asked of the host here.
///
/// The plugin's name is the one the host loaded it under, recorded at create:
/// call it from create or later. The path is checked against the plugin-path
/// grammar; whether the asset exists is checked when the address resolves.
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

    /// `plugin_file_in` builds the same address `heph.plugin.file` gives, with
    /// no call into the host; a path outside the plugin-path grammar is refused
    /// at the call. That `plugin_file` has the plugin's own name, `plugin-runtime`'s
    /// tests hold over a library.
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
