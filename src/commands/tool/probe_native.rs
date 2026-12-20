//! `heph tool probe-native <library>` (hidden): what a built plugin library
//! reports, as JSON `{"abi": "x.y.z", "kinds": [...]}`, for
//! `tools/pluginmanifest`, which writes the release manifest from it. The
//! library is loaded through `core.native`'s own loader (the one caller of
//! `load_stable`), outside any workspace.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::commands::bootstrap;
use crate::engine::{Config, Engine, HomeDir};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The built plugin library (`.so` / `.dylib`).
    pub library: PathBuf,
}

pub fn execute(args: &Args) -> anyhow::Result<()> {
    bootstrap::block_on(probe(args.library.clone()))?
}

async fn probe(library: PathBuf) -> anyhow::Result<()> {
    let library = std::path::absolute(&library)
        .with_context(|| format!("resolving {}", library.display()))?;
    // A throwaway workspace: the library's `create` is handed a root and a
    // home, and must not touch the caller's.
    let dir = hcore::fsutil::tempdir().context("creating the probe workspace")?;
    let root = dir.path().to_path_buf();
    let home = HomeDir::resolve(&root, None).context("resolving the probe home")?;
    let engine = Engine::new(Config::new(root, home)).context("building the probe engine")?;
    let probe = engine.probe_native_library(&library)?;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &probe).context("writing the probe")?;
    writeln!(out).context("writing the probe")
}
