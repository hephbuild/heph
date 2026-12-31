//! More than one plugin in this process, and one more than once.

use super::*;
use std::sync::Barrier;

/// Its statics are shared, its connections are not.
#[test]
fn the_same_library_twice() {
    let dir = Dir::new();
    for path in [dir.plugin_c(), dir.rust("native_first")] {
        let link = path.with_extension("link");
        std::os::unix::fs::symlink(&path, &link).expect("a link");
        let first = connect(&loaded(&path)).connection;
        let second = connect(&loaded(&path)).connection;
        let linked = connect(&loaded(&link)).connection;
        assert_eq!(count(first.peer()), 1);
        assert_eq!(count(second.peer()), 2);
        assert_eq!(count(linked.peer()), 3);
        let closed = first.peer();
        drop(first);
        let gone = closed.call(COUNT, &[], Refs::none());
        assert!(matches!(gone, Err(Failure::Gone)), "{gone:?}");
        assert_eq!(count(second.peer()), 4);
        assert!(ask(linked.peer(), "still").ends_with("heard still!"));
    }
}

#[test]
fn a_copy_is_another_plugin() {
    let (one, two) = (Dir::new(), Dir::new());
    let c = one.plugin_c();
    let copy = one.path().join("copy.so");
    std::fs::copy(&c, &copy).expect("copying it");
    let rust = |dir: &Dir| dir.rust("native_first");
    for (path, copy) in [(c, copy), (rust(&one), rust(&two))] {
        let (first, second) = (connect(&loaded(&path)), connect(&loaded(&copy)));
        assert_eq!(count(first.connection.peer()), 1);
        assert_eq!(count(second.connection.peer()), 1);
        assert_eq!(count(first.connection.peer()), 2);
    }
}

/// Two Rust plugins of one source: every name in one is also in the other.
#[test]
fn two_plugins_with_the_same_names() {
    let dir = Dir::new();
    let first = loaded(&dir.rust("native_first"));
    let second = loaded(&dir.rust("native_second"));
    works(&first, "rust 1");
    works(&second, "rust 2");
    works(&first, "rust 1");
    assert_eq!(count(connect(&first).connection.peer()), 3);
    assert_eq!(count(connect(&second).connection.peer()), 2);
}

/// In C a function of one's own is found by its name, like one of any other
/// library. On Linux only `RTLD_LOCAL` keeps these two apart.
#[test]
fn two_plugins_with_a_helper_of_the_same_name() {
    let dir = Dir::new();
    let library = |n: i32| {
        let source = format!(
            "int counted; int helper(void) {{ return {n} + ++counted; }}\n\
             int heph_plugin_connect(void) {{ return helper(); }}"
        );
        let path = dir.c(&format!("plugin{n}"), &source, &[]);
        let (_, symbol) = find(KNOWN, &path).expect("a plugin");
        symbol
    };
    let (first, second) = (library(10), library(20));
    assert_eq!((answer(first), answer(second)), (11, 21));
    assert_eq!((answer(first), answer(second)), (12, 22));
}

/// What a long-running heph (the editor's) does after a rebuild. See [`load`].
#[test]
fn a_replaced_library_keeps_its_old_code() {
    let dir = Dir::new();
    let build = |name: &str, n: i32| {
        let source = format!("int heph_plugin_connect(void) {{ return {n}; }}");
        dir.c(name, &source, &[])
    };
    let says = |path: &Path| answer(find(KNOWN, path).expect("a plugin").1);
    let path = build("plugin", 1);
    assert_eq!(says(&path), 1);
    std::fs::rename(build("rebuilt", 2), &path).expect("replacing it");
    assert_eq!(says(&path), 1);
    let elsewhere = dir.path().join("elsewhere.so");
    std::fs::copy(&path, &elsewhere).expect("copying it");
    assert_eq!(says(&elsewhere), 2);
}

/// Threads load the same libraries at the same time, so some find a library
/// half loaded.
#[test]
fn many_threads() {
    const EACH: u32 = 8;
    let (dir, other) = (Dir::new(), Dir::new());
    let plugins = [
        (dir.plugin_c(), "c"),
        (dir.rust("native_first"), "rust 1"),
        (other.rust("native_first"), "rust 1"),
        (dir.rust("native_second"), "rust 2"),
    ];
    let start = Barrier::new(plugins.len() * EACH as usize);
    std::thread::scope(|threads| {
        for (path, name) in &plugins {
            for _ in 0..EACH {
                threads.spawn(|| {
                    start.wait();
                    works(&loaded(path), name);
                });
            }
        }
    });
    for (path, _) in &plugins {
        assert_eq!(count(connect(&loaded(path)).connection.peer()), EACH + 1);
    }
}
