//! `heph tool probe-native <library>` (hidden): what a built plugin library
//! reports, as JSON `{"requires": {"protocol": [1, 1]}, "kinds": [...]}`. The
//! author of a native plugin writes both in its manifest. `heph-bench` uses the
//! command too.
//!
//! `core.native`'s own loader loads the library, outside any workspace. So a
//! library that heph would not load is an error here, for example one built
//! before heph's plugin protocol. `HEPH_PROTOCOL_*` changes nothing.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::commands::bootstrap;
use crate::engine::config_yaml::Options;
use crate::engine::{Config, Engine, HomeDir};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The built plugin library (`.so` / `.dylib`).
    pub library: PathBuf,
    /// The plugin's `options:` map, as JSON or YAML, for a library whose
    /// `create` refuses to run without one (e.g. `{"gotool": "host"}`).
    #[arg(long)]
    pub options: Option<String>,
}

pub fn execute(args: &Args) -> anyhow::Result<()> {
    let options: Options = match &args.options {
        Some(text) => serde_yaml::from_str(text).context("parsing --options")?,
        None => Options::new(),
    };
    bootstrap::block_on(probe(args.library.clone(), options))?
}

async fn probe(library: PathBuf, options: Options) -> anyhow::Result<()> {
    let library = std::path::absolute(&library)
        .with_context(|| format!("resolving {}", library.display()))?;
    // A temporary workspace: the library's `create` gets a root and a home, and
    // must not touch the caller's.
    let dir = hcore::fsutil::tempdir().context("creating the probe workspace")?;
    let root = dir.path().to_path_buf();
    let home = HomeDir::resolve(&root, None).context("resolving the probe home")?;
    let engine = Engine::new(Config::new(root, home)).context("building the probe engine")?;
    let probe = engine.probe_native_library(&library, options)?;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &probe).context("writing the probe")?;
    writeln!(out).context("writing the probe")
}
