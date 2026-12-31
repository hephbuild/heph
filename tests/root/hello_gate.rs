//! Guards that nothing reads a plugin's hello through the protobuf library.
//!
//! The hello is the one message of the plugin protocol whose reading rules
//! are frozen (`proto/protocol/hello.proto`): how heph reads any bytes may never
//! change. How a protobuf library reads bytes that no sender writes can change
//! with its version, so `plugin_abi::agree` reads the hello by hand. A generated
//! type would work on every hello that a test sends, and could differ on those
//! bytes.
//!
//! The rule: no Rust file of the checkout, generated ones included, has the
//! hello's package in it, as a path or as a type's full name, which every
//! generated type carries. A text scan, no build.

use super::execrunner_gate::{repo_root, rust_files};

/// In two parts, so that this file does not have them.
const PACKAGE: [&str; 2] = [concat!("heph.", "hello."), concat!("heph::", "hello")];

fn names_the_package(text: &str) -> bool {
    PACKAGE.iter().any(|package| text.contains(package))
}

#[test]
fn nothing_reads_a_hello_through_the_library() {
    let root = repo_root();
    let mut files = Vec::new();
    for dir in ["src", "crates", "tools", "tests"] {
        rust_files(&root.join(dir), &mut files);
    }
    let mut found = Vec::new();
    let mut generated = 0;
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read a source file");
        // What a generated type carries is in the text as this gate looks for it.
        generated += usize::from(text.contains("\"heph.protocol.CreateRequest\""));
        if names_the_package(&text) {
            found.push(
                file.strip_prefix(&root)
                    .unwrap_or(file)
                    .display()
                    .to_string(),
            );
        }
    }
    assert!(
        generated > 0,
        "the plugin protocol's generated code was not scanned"
    );
    assert!(
        found.is_empty(),
        "these files use a generated hello; read it with `plugin_abi::agree::Hello::decode`:\n  {}",
        found.join("\n  ")
    );
}

#[test]
fn finds_a_generated_hello() {
    let name = format!("const FULL_NAME: &'static str = \"{}Hello\";", PACKAGE[0]);
    assert!(names_the_package(&name));
    let path = format!("use protocol::{}::Hello;", PACKAGE[1]);
    assert!(names_the_package(&path));
    assert!(!names_the_package(
        "as `hello.proto` says; self.heph.hello(side)"
    ));
}
