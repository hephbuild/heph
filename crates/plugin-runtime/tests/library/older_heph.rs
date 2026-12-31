//! A heph older than this plugin interface refuses a plugin that uses it. The refusal is that heph's own
//! message about versions. It calls only the plugin's function that reports a version.

use super::*;
use plugin_link_native::load as load_library;

/// The version check of ABI 0.27.1, the last ABI older than this interface. It is a copy of that heph's
/// `crates/plugin-stabby/src/load_stable.rs`, with the constants of its `crates/plugin-abi/src/lib.rs`.
/// Do not change it: released hephs do exactly this.
mod v0_27_1 {
    const ABI_SEMVER: &str = "0.27.1";
    const MIN_PLUGIN_ABI: &str = "0.27.0";
    const ABI_SEMVER_SYMBOL: &[u8] = b"heph_plugin_abi_semver";
    type AbiSemverFn = unsafe extern "C" fn() -> *const std::ffi::c_char;

    /// The start of that heph's `load`, up to the point where it accepts the plugin's version.
    pub(super) fn load(path: &std::path::Path) -> anyhow::Result<()> {
        // SAFETY: the library does nothing as it is opened.
        let lib = unsafe { libloading::Library::new(path) }?;
        let reported_abi = plugin_abi_version(&lib);
        check_plugin_abi(path, reported_abi.as_deref())
    }

    fn abi_refusal(path: &std::path::Path, detail: std::fmt::Arguments<'_>) -> String {
        format!(
            "plugin {} was built against a different heph ABI ({detail}); rebuild it against \
             this heph, or reinstall plugins from the same release as this heph",
            path.display(),
        )
    }

    fn plugin_abi_version(lib: &libloading::Library) -> Option<String> {
        // SAFETY: `ABI_SEMVER_SYMBOL`'s type is fixed by contract.
        let entry = unsafe { lib.get::<AbiSemverFn>(ABI_SEMVER_SYMBOL) }.ok()?;
        // SAFETY: the entry takes no arguments and returns a pointer to a
        // `'static` string, by the same contract.
        let ptr = unsafe { entry() };
        if ptr.is_null() {
            return Some(String::new());
        }
        // SAFETY: non-null, and NUL-terminated and `'static` by contract.
        let reported = unsafe { std::ffi::CStr::from_ptr(ptr) };
        Some(reported.to_string_lossy().into_owned())
    }

    fn accepted_plugin_abi() -> anyhow::Result<semver::VersionReq> {
        use anyhow::Context as _;
        semver::VersionReq::parse(&format!("^{MIN_PLUGIN_ABI}")).context("parsing MIN_PLUGIN_ABI")
    }

    fn check_plugin_abi(path: &std::path::Path, reported: Option<&str>) -> anyhow::Result<()> {
        use anyhow::Context as _;
        use semver::Version;
        let host = Version::parse(ABI_SEMVER).context("parsing the host's ABI_SEMVER")?;
        let req = accepted_plugin_abi()?;
        let accepts = format!("host {host}, which loads {req}");
        let Some(reported) = reported else {
            anyhow::bail!(abi_refusal(
                path,
                format_args!("it reports no ABI version, so it predates 0.17.0; {accepts}")
            ));
        };
        let plugin = match Version::parse(reported) {
            Ok(v) => v,
            Err(_) => anyhow::bail!(abi_refusal(
                path,
                format_args!(
                    "it reports ABI version {reported:?}, which is not a version; {accepts}"
                )
            )),
        };
        if req.matches(&plugin) {
            return Ok(());
        }
        if plugin > host {
            anyhow::bail!(abi_refusal(
                path,
                format_args!(
                    "plugin {plugin}, newer than this heph, which is unsupported; {accepts}"
                )
            ));
        }
        anyhow::bail!(abi_refusal(
            path,
            format_args!("plugin {plugin}; {accepts}")
        ))
    }
}

/// How many times something connected to the library that is in memory from `path`.
fn connects(path: &Path) -> usize {
    // SAFETY: the library does nothing as it is opened.
    let library = unsafe { libloading::Library::new(path) }.expect("the library");
    // SAFETY: `fixture/says.rs` has it with this signature.
    let connects = unsafe { library.get::<extern "C" fn() -> usize>(b"host_fixture_connects") };
    connects.expect("its counter")()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_heph_says_that_the_plugin_is_newer() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A copy: no other test connects to it.
    let path = dir.path().join("plugin");
    std::fs::copy(library(), &path).expect("a library of its own");
    // Keeps the library in memory, and its counter with it.
    let held = load_library(&path).expect("the library");

    let refused = v0_27_1::load(&path).expect_err("it is newer");
    assert_eq!(
        format!("{refused:#}"),
        format!(
            "plugin {} was built against a different heph ABI (plugin 1.0.0, newer than this heph, \
             which is unsupported; host 0.27.1, which loads ^0.27.0); rebuild it against this heph, or \
             reinstall plugins from the same release as this heph",
            path.display()
        )
    );
    assert_eq!(connects(&path), 0, "it was refused before anything else");

    // This heph loads the same library, which also shows that the counter works.
    let given = given("fixture", dir.path());
    drop(load(&path, &given, Handle::current()).expect("a plugin"));
    assert_eq!(connects(&path), 1);
    drop(held);
}
