//! A plugin's assets, as the host answers `ctx.asset` for them.

pub(crate) use protocol::{answer, read};

mod protocol {
    use super::{HostAssetFile, HostAssetTree, HostAssets};
    use crate::call::work;
    use anyhow::{Context as _, bail};
    use futures::FutureExt as _;
    use futures::future::{Either, select};
    use hplugin::error::CancelledError;
    use plugin_abi::convert::asset::{Asset, Entry, Facts, asset_request_from_pb, asset_to_pb};
    use plugin_abi::protocol::pb;
    use plugin_abi::session::Cx;
    use plugin_abi::session::cancel::Reason;
    use std::panic::AssertUnwindSafe;
    use std::sync::Arc;
    use tokio::runtime::Handle;

    /// Answers `heph.asset` out of `assets`, `None` for a plugin without a manifest.
    ///
    /// When the plugin cancels or drops the call, `assets` stops waiting. A cancelled call ends only
    /// after that, so the plugin's next one joins no fetch that this one has given up.
    pub(crate) async fn answer(
        assets: Option<&Arc<dyn HostAssets>>,
        on: &Handle,
        request: pb::AssetRequest,
        cx: &Cx,
    ) -> anyhow::Result<pb::AssetReply> {
        let name = asset_request_from_pb(request)?;
        read_until(assets, on, &name, cx.cancelled()).await
    }

    /// Reads the asset `name` out of `assets` for a guest, whose host gets it with the guest.
    pub(crate) async fn read(
        assets: Option<&Arc<dyn HostAssets>>,
        on: &Handle,
        name: &str,
    ) -> anyhow::Result<pb::AssetReply> {
        read_until(assets, on, name, std::future::pending()).await
    }

    async fn read_until(
        assets: Option<&Arc<dyn HostAssets>>,
        on: &Handle,
        name: &str,
        cancelled: impl Future<Output = Reason> + Send + 'static,
    ) -> anyhow::Result<pb::AssetReply> {
        let assets = assets.cloned().with_context(|| {
            format!(
                "reading asset {name:?}: this plugin was not loaded from a manifest, so it ships \
                 no files"
            )
        })?;
        let name = name.to_owned();
        let read = async move {
            let tree = AssertUnwindSafe(async { assets.asset(&name).await }).catch_unwind();
            let tree = match select(Box::pin(tree), Box::pin(cancelled)).await {
                Either::Left((tree, _)) => tree,
                Either::Right(_) => return Err(CancelledError.into()),
            };
            let tree = tree.unwrap_or_else(|panic| {
                let text = hcore::panics::panic_text(&*panic);
                bail!("reading asset {name:?} panicked in the host: {text}")
            })?;
            asset_to_pb(asset(&name, tree)?).with_context(|| format!("reading asset {name:?}"))
        };
        work(on, read).await
    }

    fn asset(name: &str, tree: HostAssetTree) -> anyhow::Result<Asset> {
        let HostAssetTree {
            root,
            is_file,
            files,
        } = tree;
        let files = files.into_iter().map(|file| {
            let HostAssetFile {
                relpath: path,
                sha256,
                executable,
            } = file;
            let sha256 = (!sha256.is_empty()).then(|| checksum(&sha256)).transpose();
            let bad = || format!("asset {name} file {path:?}: bad sha256");
            let sha256 = sha256.with_context(bad)?;
            let facts = Facts { sha256, executable };
            Ok(Entry { path, facts })
        });
        let mut files = files.collect::<anyhow::Result<Vec<_>>>()?;
        if is_file {
            return match files.pop() {
                Some(Entry { path, facts }) if files.is_empty() && path == name => {
                    Ok(Asset::File { path: root, facts })
                }
                _ => bail!("asset {name}: a file asset must list exactly one file, named {name:?}"),
            };
        }
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let pairs = files.iter().zip(files.iter().skip(1));
        if let Some((twice, _)) = pairs.into_iter().find(|(a, b)| a.path == b.path) {
            bail!("asset {name}: file {:?} is listed twice", twice.path);
        }
        Ok(Asset::Directory { root, files })
    }

    fn checksum(text: &str) -> anyhow::Result<[u8; 32]> {
        let mut sum = [0; 32];
        match hex::decode_to_slice(text, &mut sum) {
            Ok(()) => Ok(sum),
            Err(_) => bail!("{text:?} is not 64 hex digits"),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The kind is what heph's reader says. A directory whose one file has the asset's name stays
        /// a directory.
        #[test]
        fn heph_says_whether_an_asset_is_a_file() {
            let read = |is_file, files: &[(&str, &str)]| {
                let files = files.iter().map(|(relpath, sha256)| HostAssetFile {
                    relpath: (*relpath).to_owned(),
                    sha256: (*sha256).to_owned(),
                    executable: true,
                });
                let tree = HostAssetTree {
                    root: "/store/x".into(),
                    is_file,
                    files: files.collect(),
                };
                asset("tool", tree).map_err(|why| format!("{why:#}"))
            };
            let sum = "07".repeat(32);
            let facts = |sha256| Facts {
                sha256,
                executable: true,
            };
            let file = Asset::File {
                path: "/store/x".into(),
                facts: facts(Some([7; 32])),
            };
            assert_eq!(read(true, &[("tool", &sum)]), Ok(file));
            let directory = |files: &[(&str, Option<[u8; 32]>)]| Asset::Directory {
                root: "/store/x".into(),
                files: files
                    .iter()
                    .map(|(path, sum)| Entry {
                        path: (*path).to_owned(),
                        facts: facts(*sum),
                    })
                    .collect(),
            };
            let one = directory(&[("tool", Some([7; 32]))]);
            assert_eq!(read(false, &[("tool", &sum)]), Ok(one));
            // The files are sorted by the bytes of their paths. A file of the user's own has no
            // checksum.
            let sorted = directory(&[("a-b", None), ("a/b", Some([7; 32]))]);
            assert_eq!(read(false, &[("a/b", &sum), ("a-b", "")]), Ok(sorted));

            let misnamed = "asset tool: a file asset must list exactly one file, named \"tool\"";
            for files in [&[][..], &[("x", "")], &[("tool", ""), ("tool", "")]] {
                assert_eq!(read(true, files), Err(misnamed.to_owned()));
            }
            let bad = "asset tool file \"a\": bad sha256: \"abc\" is not 64 hex digits";
            assert_eq!(read(false, &[("a", "abc")]), Err(bad.to_owned()));
            let twice = "asset tool: file \"a\" is listed twice";
            let files = [("a", ""), ("b", ""), ("a", "")];
            assert_eq!(read(false, &files), Err(twice.to_owned()));
        }
    }
}

/// One asset of the calling plugin as the host resolved it, before it
/// crosses the plugin interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAssetTree {
    /// A directory for an archive or a `local` tree; the file itself for a
    /// file asset.
    pub root: std::path::PathBuf,
    /// Whether it is a file asset. `files` cannot tell this: a directory can
    /// also hold one file with the asset's name.
    pub is_file: bool,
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
