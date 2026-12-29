//! What the tests with a real plugin library share: the library cargo built, its manifest, and the
//! process that a plugin starts.

use engine::engine::Engine;
use engine::engine::config_yaml::{PluginIdentifier, PluginSpec};
use hproc::process_supervisor;
use std::io::{Read as _, Write as _};
use std::os::fd::IntoRawFd as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A supervisor that takes everything and does nothing: every process that ends
/// here is ended by the engine.
#[derive(Debug)]
struct Taking;

impl process_supervisor::SupervisorSink for Taking {
    fn track(&self, _: i32) -> anyhow::Result<()> {
        Ok(())
    }
    fn untrack(&self, _: i32) -> anyhow::Result<()> {
        Ok(())
    }
    fn register_fuse_root(&self, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The test's end of the socket a started process answers on.
pub struct Process(pub UnixStream);

impl Process {
    /// Whether it lives: it answers, however late a signal lands.
    pub fn answers(&mut self) -> bool {
        let mut answer = [0; 4];
        self.0.write_all(b"ping").is_ok()
            && self.0.read_exact(&mut answer).is_ok()
            && answer == *b"ping"
    }

    /// Waits for its end, which only a signal brings: its input is open.
    pub fn assert_ended(&mut self) {
        let read = self.0.read(&mut [0]).expect("the process was not ended");
        assert_eq!(read, 0);
    }
}

/// A socket's two ends: the test's, and a descriptor for the plugin to own.
pub fn socket() -> (UnixStream, i32) {
    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    // Only for a process that is wrongly left alone: a failure, not a hang.
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .expect("read timeout");
    (ours, theirs.into_raw_fd())
}

/// A copy of the library that cargo built of the example `library`, so that no other test shares its
/// statics, and the manifest of a plugin in it.
pub struct Plugin {
    pub dir: hcore::fsutil::TempDir,
    pub library: String,
}

impl Plugin {
    pub fn new(library: &str) -> Self {
        process_supervisor::init_with_sink(Box::new(Taking));
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let built = built(library);
        let file = built.file_name().expect("its name");
        std::fs::copy(&built, dir.path().join(file)).expect("copy the library");
        let library = file.to_string_lossy().into_owned();
        Self { dir, library }
    }

    /// Loads it into `engine` as the plugin `name`, which has components of `kinds`.
    pub fn register(
        &self,
        engine: &mut Engine,
        name: &str,
        kinds: &[&str],
        options: impl IntoIterator<Item = (&'static str, serde_yaml::Value)>,
    ) -> anyhow::Result<()> {
        engine.register_plugins(&[self.named(name, kinds, options)?])
    }

    /// The same as a workspace's configuration has it. An engine takes all of its plugins at once.
    pub fn named(
        &self,
        name: &str,
        kinds: &[&str],
        options: impl IntoIterator<Item = (&'static str, serde_yaml::Value)>,
    ) -> anyhow::Result<PluginSpec> {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            os => os,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            arch => arch,
        };
        // What it says itself. A library that does not is refused by the test
        // that loads it, whatever is written here.
        let says = hplugin_runtime::load::required(&self.dir.path().join(&self.library));
        let requires = match says {
            Ok(requires) => requires.to_json(),
            Err(_) => serde_json::json!({"protocol": [1, 1]}),
        };
        let entries = kinds.iter().map(|&kind| (kind, "lib"));
        let manifest = serde_json::json!({
            "manifest": 1,
            "name": name,
            "version": "test",
            "host": {"name": "core.native", "requires": requires},
            "entries": entries.collect::<std::collections::BTreeMap<_, _>>(),
            "assets": {
                "lib": [{"os": os, "arch": arch, "local": &self.library}],
                "note": [{"local": "note"}],
            },
        });
        let at = self.dir.path().join(format!("{name}.json"));
        std::fs::write(self.dir.path().join("note"), "a note")?;
        std::fs::write(&at, manifest.to_string())?;
        Ok(PluginSpec {
            identifier: PluginIdentifier::Path(at.display().to_string()),
            options: options
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
            checksum: None,
            remote_cache_writes: false,
        })
    }
}

/// What cargo built of the example, in `target/<profile>/examples/`. How far
/// above this test that is depends on cargo's version.
fn built(library: &str) -> PathBuf {
    let name = format!(
        "examples/{}{library}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    std::env::current_exe()
        .expect("this test's path")
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|library| library.exists())
        .expect("run `cargo build -p engine --examples` first, with this test's features")
}
