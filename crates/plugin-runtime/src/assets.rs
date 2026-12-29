//! A plugin's assets, as the host answers `ctx.asset` for them.

/// One asset of the calling plugin as the host resolved it, before it
/// crosses the plugin interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAssetTree {
    /// A directory for an archive or a `local` tree; the file itself for a
    /// file asset.
    pub root: std::path::PathBuf,
    /// Every regular file, sorted by relpath bytes; a file asset's one file
    /// is named by the asset's name.
    pub files: Vec<HostAssetFile>,
}

/// One regular file of a [`HostAssetTree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAssetFile {
    pub relpath: String,
    /// 64 lowercase hex for a stored asset; empty for a `local` one, whose
    /// digests the plugin computes itself.
    pub sha256: String,
    pub executable: bool,
}

/// The host's side of a native plugin's `ctx.asset`: one per plugin
/// instance, answering for that plugin's assets only.
pub trait HostAssets: Send + Sync {
    /// The plugin's asset `name`, usable for as long as the engine lives.
    /// Dropping the future stops waiting: a shared fetch it joined goes on
    /// while another caller waits on it.
    fn asset(
        &self,
        name: &str,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<HostAssetTree>>;
}
