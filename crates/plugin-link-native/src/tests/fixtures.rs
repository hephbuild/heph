//! The plugins the tests load: `fixture/` in Rust, built by cargo as examples,
//! and in C, built here.

use super::stamp::stamp;
use crate::{NativePlugin, load};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Dir(tempfile::TempDir);

impl Dir {
    pub fn new() -> Self {
        Self(tempfile::tempdir().expect("tempdir"))
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// A copy of its own of a Rust fixture, so that a test which counts shares
    /// its statics with no other.
    pub fn rust(&self, example: &str) -> PathBuf {
        let copy = self.path().join(library_name(example));
        std::fs::copy(built(example), &copy).expect("copying a fixture");
        copy
    }

    /// Compiles `source` into the library `name`. A missing compiler fails the
    /// test: a skip would read as a pass.
    pub fn c(&self, name: &str, source: &str, args: &[&str]) -> PathBuf {
        let file = self.path().join(format!("{name}.c"));
        std::fs::write(&file, source).expect("writing a C file");
        let library = self.path().join(library_name(name));
        let crates = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let out = Command::new(&cc)
            .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-O1"])
            .args(["-shared", "-fPIC", "-I"])
            .arg(crates.join("../plugin-abi/include"))
            .arg(&file)
            .arg("-o")
            .arg(&library)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("cannot run {cc:?} (use the devenv shell): {e}"));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}.c:\n{said}");
        library
    }

    /// The plugin in C.
    pub fn plugin_c(&self) -> PathBuf {
        self.c("plugin", include_str!("../../fixture/plugin.c"), &[])
    }
}

pub fn library_name(name: &str) -> String {
    format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// What cargo built of an example, which has to be what `fixture/` says now.
fn built(example: &str) -> PathBuf {
    const RUN: &str = "run the tests of the whole crate, without `--lib`: \
                       cargo test -p plugin-link-native";
    let exe = std::env::current_exe().expect("this test's path");
    // `target/<profile>/examples/`. How far above the test that is depends on
    // cargo's version.
    let name = Path::new("examples").join(library_name(example));
    let library = exe
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|library| library.exists())
        .unwrap_or_else(|| panic!("{example} is not built; {RUN}"));
    // SAFETY: a fixture's initializers do nothing.
    let loaded = unsafe { libloading::Library::new(&library) }.expect("loading a fixture");
    // SAFETY: the type it has in `fixture/`.
    let built = unsafe { loaded.get::<*const u64>("FIXTURE_STAMP") }.expect("its stamp");
    // SAFETY: a static of the library, which is still loaded.
    let built = unsafe { built.read() };
    let source: &[u8] = match example {
        "native_number1" => include_bytes!("../../../plugin-abi/tests/number1/plugin.rs"),
        _ => include_bytes!("../../fixture/shared.rs"),
    };
    let now = stamp(source);
    assert_eq!(built, now, "{} is stale; {RUN}", library.display());
    library
}

pub fn loaded(path: &Path) -> NativePlugin {
    load(path).unwrap_or_else(|e| panic!("{e}"))
}
