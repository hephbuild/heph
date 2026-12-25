//! Tests of the stabby surface itself, kept out of `abi.rs` so a test edit
//! does not read as an ABI change to `scripts/abi-check.sh`.

use crate::abi::{AssetFile, AssetTree};
use stabby::abi::IStable;

/// `(field, type name, type module)` of a stabby struct, from its type
/// report, in declaration order (the report lists them last first).
fn fields<T: IStable>() -> Vec<(String, String, String)> {
    let mut fields: Vec<_> = T::REPORT
        .fields()
        .map(|f| {
            (
                f.name.as_str().to_owned(),
                f.ty.name.as_str().to_owned(),
                f.ty.module.as_str().to_owned(),
            )
        })
        .collect();
    fields.reverse();
    fields
}

/// A field type that is stabby's own (`SString`, `SVec`) or a fixed-width
/// primitive: nothing whose layout depends on a `cfg`.
fn stabby_or_primitive((field, name, module): &(String, String, String)) {
    let primitive = matches!(name.as_str(), "bool" | "u8" | "u32" | "u64" | "i32" | "i64");
    assert!(
        primitive || module.starts_with("stabby"),
        "field {field} is {module}::{name}, neither a stabby type nor a fixed-width primitive"
    );
}

/// `ctx_asset_abi_types`: `AssetTree` and `AssetFile` hold stabby types and
/// fixed-width primitives only, in the frozen field order; and
/// `scripts/abi-check.sh` refuses this `abi.rs` without a version bump.
#[test]
fn ctx_asset_abi_types() {
    let tree = fields::<AssetTree>();
    let names: Vec<&str> = tree.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(names, ["root", "files", "error"]);
    tree.iter().for_each(stabby_or_primitive);

    let file = fields::<AssetFile>();
    let names: Vec<&str> = file.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(names, ["relpath", "sha256", "executable"]);
    file.iter().for_each(stabby_or_primitive);
    assert_eq!(file.get(2).map(|f| f.1.as_str()), Some("bool"));

    abi_check_needs_the_bump();
}

/// Runs `scripts/abi-check.sh` in a scratch repository: a base at 0.26.0
/// with an older `abi.rs`, then this tree's `abi.rs` without a bump (refused)
/// and with this tree's `ABI_SEMVER` (accepted).
fn abi_check_needs_the_bump() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/abi-check.sh");
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let write = |rel: &str, text: &str| {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    };
    let version = |v: &str| format!("pub const ABI_SEMVER: &str = \"{v}\";\n");
    git(&["init", "-q"]);
    write("crates/plugin-abi/src/lib.rs", &version("0.26.0"));
    write("crates/plugin-stabby/src/abi.rs", "// 0.26.0's surface\n");
    // The script reads the stabby pin from these; unchanged here.
    for manifest in [
        "crates/plugin-stabby/Cargo.toml",
        "crates/plugin-sdk/Cargo.toml",
        "crates/plugin-go-cdylib/Cargo.toml",
    ] {
        write(manifest, "stabby = \"72.1\"\n");
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);

    let check = || {
        std::process::Command::new("bash")
            .arg(&script)
            .arg(&base)
            .current_dir(repo)
            .output()
            .expect("abi-check runs")
    };
    write("crates/plugin-stabby/src/abi.rs", include_str!("abi.rs"));
    git(&["commit", "-q", "-am", "ctx.asset"]);
    let refused = check();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("ABI surface changed but ABI_SEMVER did not move"),
        "{refused:?}"
    );

    assert_ne!(plugin_abi::ABI_SEMVER, "0.26.0", "ctx.asset is a break");
    write(
        "crates/plugin-abi/src/lib.rs",
        &version(plugin_abi::ABI_SEMVER),
    );
    git(&["commit", "-q", "-am", "bump"]);
    let accepted = check();
    assert!(accepted.status.success(), "{accepted:?}");
}
