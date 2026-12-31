//! Descriptors from `.proto` files.

use anyhow::{Context, bail};
use std::path::Path;
use std::process::Command;

/// The serialized `FileDescriptorSet` of every `.proto` file in `dir`, a directory below the buf
/// workspace at `root`, with what they import. Runs `buf`, which the dev shell provides, and
/// reaches no network.
pub fn build(root: &Path, dir: &Path) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("buf")
        .args([
            "build",
            "--as-file-descriptor-set",
            "-o",
            "-#format=binpb",
            "--path",
        ])
        .arg(dir)
        .current_dir(root)
        .output()
        .context("running `buf build`; the dev shell provides buf")?;
    if !out.status.success() {
        bail!(
            "`buf build` refused {}:\n{}",
            root.join(dir).display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

/// [`build`] of `schema`, a protocol of its own, with the annotations of the checkout at `root`.
/// It gets a buf workspace of its own too, because the checkout's holds only `proto`.
pub fn build_toy(root: &Path, schema: &str) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir().context("creating a directory for the toy protocol")?;
    let proto = dir.path().join("proto");
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(proto.join("protocol"))?;
        std::fs::create_dir_all(proto.join("toy"))?;
        let module = "version: v2\nmodules:\n  - path: proto\n";
        std::fs::write(dir.path().join("buf.yaml"), module)?;
        let options = "protocol/options.proto";
        std::fs::copy(root.join("proto").join(options), proto.join(options))?;
        std::fs::write(proto.join("toy/toy.proto"), schema)
    };
    write().context("writing the toy protocol's buf workspace")?;
    build(dir.path(), Path::new("proto/toy"))
}
