//! Everything that is no plugin this heph can use, and what is said about it.

use super::*;
use std::process::Command;

fn refused(path: &Path) -> Reason {
    let error = load(path).expect_err("no plugin");
    assert_eq!(error.path, path);
    assert_eq!(
        error.to_string(),
        format!("{}: {}", path.display(), error.reason)
    );
    error.reason
}

fn says(path: &Path) -> String {
    refused(path).to_string()
}

#[test]
fn a_path_without_a_file() {
    let dir = Dir::new();
    let missing = dir.path().join("missing.so");
    assert_eq!(
        says(&missing),
        "there is no such file. Build it, or correct the path"
    );
    std::os::unix::fs::symlink("nowhere.so", dir.path().join("link.so")).expect("a link");
    assert!(matches!(
        refused(&dir.path().join("link.so")),
        Reason::Missing
    ));

    let directory = "it is a directory. Give the path of the library itself";
    assert_eq!(says(dir.path()), directory);
    let pipe = dir.path().join("pipe.so");
    let made = Command::new("mkfifo").arg(&pipe).status();
    assert!(made.expect("running mkfifo").success());
    // `dlopen` would wait here until somebody writes to it.
    let special = "it is a pipe, a socket or a device. Give the path of the library itself";
    assert_eq!(says(&pipe), special);

    std::fs::write(dir.path().join("file"), "").expect("a file");
    let below_a_file = dir.path().join("file/plugin.so");
    assert!(matches!(refused(&below_a_file), Reason::Unreadable(_)));
    assert!(says(&below_a_file).starts_with("heph cannot read it: "));
}

#[test]
fn a_file_that_may_not_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let path = dir.plugin_c();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o0)).expect("chmod");
    let Reason::Unreadable(why) = refused(&path) else {
        panic!("{}", says(&path));
    };
    assert_eq!(why.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn a_file_that_is_no_library() {
    let dir = Dir::new();
    let path = dir.path().join(fixtures::library_name("other"));
    for text in ["", "#!/bin/sh\n", "{}"] {
        std::fs::write(&path, text).expect("a file");
        assert!(says(&path).starts_with("it is not a shared library, or it is damaged. "));
    }
    // `cc -c` instead of `-shared`.
    let args = ["-c", "-Wno-unused-command-line-argument"];
    let object = dir.c("object", "int f(void) { return 1; }", &args);
    assert!(matches!(refused(&object), Reason::NotALibrary));
}

/// macOS loads a program like a library, and then finds no entry in it.
#[test]
fn a_program() {
    let exe = std::env::current_exe().expect("this test's path");
    assert!(says(&exe).starts_with("it is a program, not a shared library. "));
}

/// Linux reports such a library as "No such file or directory".
#[test]
fn a_library_for_another_architecture() {
    let dir = Dir::new();
    let path = dir.plugin_c();
    let mut library = std::fs::read(&path).expect("reading it");
    // Where the header names the machine, and the one that this is not.
    let arm = cfg!(target_arch = "aarch64");
    let (at, machine): (usize, &[u8]) = match (cfg!(target_os = "macos"), arm) {
        (true, true) => (4, &[7, 0, 0, 1]),
        (true, false) => (4, &[12, 0, 0, 1]),
        (false, true) => (18, &[62, 0]),
        (false, false) => (18, &[183, 0]),
    };
    library[at..at + machine.len()].copy_from_slice(machine);
    let path = dir.path().join("other.so");
    std::fs::write(&path, library).expect("writing it");

    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let (this, other) = if arm {
        ("arm64", "amd64")
    } else {
        ("amd64", "arm64")
    };
    assert_eq!(
        says(&path),
        format!(
            "it is built for {os}/{other}, and this heph runs on {os}/{this}. Use the plugin's \
             build for {os}/{this}"
        )
    );
}

#[test]
fn a_library_that_is_no_plugin() {
    let dir = Dir::new();
    let other = "it is a shared library, but not one of a heph plugin. ";
    let library = dir.c("library", "int zlib_version(void) { return 1; }", &[]);
    assert!(says(&library).starts_with(other), "{}", says(&library));
}

#[test]
fn a_plugin_built_before() {
    let dir = Dir::new();
    let before = "it was built before heph's plugin protocol. ";
    let old = dir.c("old", "int heph_plugin_create(void) { return 0; }", &[]);
    assert!(says(&old).starts_with(before));
    // A plugin of the protocol exports this symbol too, beside its own entry.
    let semver = "const char *heph_plugin_abi_semver(void) { return \"1.0.0\"; }";
    assert!(says(&dir.c("semver", semver, &[])).starts_with(before));
    let new = format!("{semver} int heph_plugin_connect(void) {{ return 0; }}");
    loaded(&dir.c("new", &new, &[]));
}

/// A function that exists nowhere is found when loading, not in the middle of a
/// build. That another plugin has one of this name does not help.
#[test]
fn a_function_that_is_missing() {
    const UNDEFINED: &[&str] = match cfg!(target_os = "macos") {
        true => &["-Wl,-undefined,dynamic_lookup"],
        false => &[],
    };
    let dir = Dir::new();
    let other = "int heph_plugin_connect(void) { return 1; } int helper_of_one(void) { return 1; }";
    loaded(&dir.c("other", other, &[]));
    let source =
        "int helper_of_one(void); int heph_plugin_connect(void) { return helper_of_one(); }";
    let lacking = says(&dir.c("lacking", source, UNDEFINED));
    let ours = "the system cannot load it. Either this machine lacks something that the plugin \
                needs, or the plugin's build is wrong. The system says: ";
    let words = lacking
        .strip_prefix(ours)
        .unwrap_or_else(|| panic!("{lacking}"));
    assert!(words.contains("helper_of_one"), "{words}");
}

/// The same for a library it was linked with.
#[test]
fn a_library_that_is_missing() {
    let dir = Dir::new();
    let needed = dir.c("needed", "int helper(void) { return 1; }", &[]);
    let source = "int helper(void); int heph_plugin_connect(void) { return helper(); }";
    let lacking = dir.c("lacking", source, &[needed.to_str().expect("text")]);
    std::fs::remove_file(needed).expect("removing it");
    let said = says(&lacking);
    assert!(matches!(refused(&lacking), Reason::System(_)), "{said}");
    assert!(said.contains("needed"), "{said}");
    assert!(!said.contains('\n'), "{said}");
}

fn refuses(plugin: &NativePlugin, hello: &[u8]) -> ConnectError {
    let connected = plugin.connect(hello, Arc::new(Heph), |text| text.into());
    connected.expect_err("no connection")
}

/// It says why in its hello, and the next connection is not its concern.
#[test]
fn an_entry_that_refuses() {
    let dir = Dir::new();
    for plugin in [dir.plugin_c(), dir.rust("native_first")] {
        let plugin = loaded(&plugin);
        let ConnectError::Refused { hello } = refuses(&plugin, b"refuse") else {
            panic!("{plugin:?} did not refuse");
        };
        assert_eq!(&hello[..], b"not with this heph");
        assert_eq!(count(connect(&plugin).connection.peer()), 1);
    }
}

#[test]
fn an_entry_that_panics() {
    let dir = Dir::new();
    let plugin = loaded(&dir.rust("native_first"));
    let ConnectError::Refused { hello } = refuses(&plugin, b"panic") else {
        panic!("it did not refuse");
    };
    let hello = String::from_utf8_lossy(&hello);
    let ours = "the plugin panicked while it was connecting: ";
    assert!(
        hello.starts_with(ours) && hello.contains("it was told to"),
        "{hello}"
    );
    works(&plugin, "rust 1");
}

#[test]
fn an_entry_that_breaks_the_rules() {
    let dir = Dir::new();
    let entry = |name: &str, status: u32| {
        let source = format!("int heph_plugin_connect(void) {{ return {status}; }}");
        refuses(&loaded(&dir.c(name, &source, &[])), b"heph")
    };
    // It fails and says nothing.
    let silent = entry("silent", 7);
    assert!(
        matches!(&silent, ConnectError::Refused { hello } if hello.is_empty()),
        "{silent:?}"
    );
    // It succeeds and gives no port.
    let empty = entry("empty", 0);
    assert!(matches!(empty, ConnectError::Broken(_)), "{empty:?}");
    assert!(
        empty
            .to_string()
            .starts_with("the plugin's side of the connection is broken: ")
    );
}

#[test]
fn a_path_with_spaces_and_other_letters() {
    let dir = Dir::new();
    let folder = dir.path().join("mes greffons é 插件");
    std::fs::create_dir(&folder).expect("a folder");
    let path = folder.join("un greffon ü.so");
    std::fs::rename(dir.plugin_c(), &path).expect("moving it");
    works(&loaded(&path), "c");
    std::fs::write(folder.join("wrong ü.so"), "").expect("a file");
    let error = load(&folder.join("wrong ü.so")).expect_err("no library");
    assert!(
        error
            .to_string()
            .contains("mes greffons é 插件/wrong ü.so: it is not")
    );
}
