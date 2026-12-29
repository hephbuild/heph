//! The header can grow: a side built against a later one works with a side
//! built today, both ways. The later header is `tools/c-layer/c/heph_plugin_2.h`.
//!
//! Each side is a library of its own, and a small process loads two of them, so
//! that a side which reads past a table dies there: every table ends where
//! nothing can be read. All sides write the same words for what they see.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tool(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/c-layer")
        .join(path)
}

/// Runs a compiler of the dev shell. A missing one fails the test: a skip would
/// read as a pass.
fn build(command: &mut Command) {
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("cannot run {command:?} (use the devenv shell): {e}"));
    assert!(
        out.status.success(),
        "{command:?}:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The shell's own C or C++ compiler, clang on macOS and gcc on Linux. Not
/// `$HEPH_CLANG`, which links nothing on Linux.
fn compiler(variable: &str, default: &str) -> Command {
    let compiler = std::env::var_os(variable).unwrap_or_else(|| default.into());
    let mut compiler = Command::new(compiler);
    // nix's hardening on Linux: its fortified headers warn when nothing is
    // optimised, and warnings are errors here.
    compiler.env("NIX_HARDENING_ENABLE", "");
    compiler
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    /// The real SDK.
    Rust,
    /// Written by hand against the header alone.
    C,
    /// The same file, compiled as C++.
    Cxx,
}

const LANGS: [Lang; 3] = [Lang::Rust, Lang::C, Lang::Cxx];

/// A side that is built, and which odd one to be.
#[derive(Clone, Debug)]
struct Side {
    lib: PathBuf,
    grown: bool,
    variant: &'static str,
}

impl Side {
    fn odd(&self, variant: &'static str) -> Self {
        Self {
            variant,
            ..self.clone()
        }
    }
}

struct Lab {
    dir: tempfile::TempDir,
    runner: PathBuf,
}

/// How a run ended, and what heph's side wrote.
#[derive(Debug)]
struct Run {
    code: Option<i32>,
    signal: Option<i32>,
    trace: String,
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = dir.path().join("runner");
        build(
            compiler("CC", "cc")
                .args(["-std=gnu11", "-Wall", "-Wextra", "-Werror", "-o"])
                .arg(&runner)
                .arg(tool("c/growth/runner.c"))
                .arg("-ldl"),
        );
        Self { dir, runner }
    }

    fn side(&self, lang: Lang, grown: bool, level: u8) -> Side {
        let lib = self
            .dir
            .path()
            .join(format!("{lang:?}-{grown}-{level}.lib"));
        match lang {
            Lang::Rust => {
                let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
                let mut rustc = Command::new(rustc);
                rustc
                    .args(["--edition=2024", "--crate-type=cdylib", "-Aunused", "-C"])
                    .arg(format!("opt-level={level}"))
                    .arg("-o")
                    .arg(&lib)
                    .arg(tool("rs/growth/side.rs"));
                if grown {
                    rustc.args(["--cfg", "grown"]);
                }
                build(&mut rustc);
            }
            Lang::C | Lang::Cxx => {
                let (mut compiler, flags) = match lang {
                    Lang::C => (compiler("CC", "cc"), ["-std=gnu11", "-xc"]),
                    _ => (compiler("CXX", "c++"), ["-std=gnu++17", "-xc++"]),
                };
                compiler
                    .args(flags)
                    .args(["-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-I"])
                    .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/include"))
                    .arg(format!("-O{level}"))
                    .arg("-o")
                    .arg(&lib)
                    .arg(tool("c/growth/side.c"));
                if grown {
                    compiler.arg("-DGROWN");
                }
                build(&mut compiler);
            }
        }
        // Loading one file twice gives one library, whose statics both would use.
        std::fs::copy(&lib, lib.with_extension("plugin")).expect("copy the library");
        Side {
            lib,
            grown,
            variant: "",
        }
    }

    /// One of each language, optimised.
    fn sides(&self, grown: bool) -> [Side; 3] {
        LANGS.map(|lang| self.side(lang, grown, 3))
    }

    fn run(&self, heph: &Side, plugin: &Side) -> Run {
        let out = Command::new(&self.runner)
            .args([heph.lib.as_os_str(), heph.variant.as_ref()])
            .arg(plugin.lib.with_extension("plugin"))
            .arg(plugin.variant)
            .output()
            .expect("run the runner");
        Run {
            code: out.status.code(),
            signal: out.status.signal(),
            trace: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

/// What heph's side writes when all is well.
fn trace(heph: &Side, plugin: &Side) -> String {
    let both = heph.grown && plugin.grown;
    let read = if both { "hello-fd" } else { "the older way" };
    let mut lines = vec!["connected".to_string()];
    if heph.grown {
        // NULL in the port of a plugin that has no feature for it.
        let fd = plugin.variant == "provides";
        lines.push(format!("fd in the plugin's port: {fd}"));
    }
    lines.extend(["echo: ping", "no such op", "pending, woken 1"].map(String::from));
    if heph.grown {
        lines.push(format!("wake_many: {}", u8::from(both)));
    }
    lines.push("ready: done".into());
    if heph.grown {
        lines.push(format!("progress: {:?}", both.then_some(7)));
    }
    lines.push(format!("read: {read}, held 0"));
    lines.push("closed\n".into());
    lines.join("\n")
}

/// A port table below the first version's size is a broken peer, whichever
/// header its reader was built with, and nothing past its end is read.
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn grown_short_table_is_refused() {
    let lab = Lab::new();
    let sides = [false, true].map(|grown| lab.sides(grown)).concat();
    for heph in &sides {
        for plugin in &sides {
            let by_plugin = lab.run(&heph.odd("short"), plugin);
            let by_heph = lab.run(heph, &plugin.odd("short"));
            for (run, word) in [(by_plugin, "refused"), (by_heph, "broken")] {
                assert!(
                    run.code == Some(3) && run.signal.is_none() && run.trace.starts_with(word),
                    "{heph:?}\n{plugin:?}\n{run:?}"
                );
            }
        }
    }
}

/// A feature that is on, and a port without its function: a broken peer. Each
/// side learns from the link that the function is missing, and says so. Where
/// the feature is off, nothing is wrong.
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn grown_feature_without_its_function_is_refused() {
    let lab = Lab::new();
    let [old, new] = [false, true].map(|grown| lab.sides(grown));
    let check = |heph: Side, plugin: Side, code: i32, words: Option<&str>| {
        let words = words.map_or_else(|| trace(&heph, &plugin), String::from);
        let run = lab.run(&heph, &plugin);
        assert_eq!(
            (run.code, run.trace),
            (Some(code), words),
            "{heph:?}\n{plugin:?}"
        );
    };
    for heph in &new {
        for plugin in &new {
            let words = Some("refused: heph has no fd\n");
            check(heph.odd("null"), plugin.clone(), 3, words);
            let words = Some("broken: the plugin has no fd\n");
            check(heph.clone(), plugin.odd("hollow"), 3, words);
            check(heph.clone(), plugin.odd("provides"), 0, None);
        }
    }
    for old in &old {
        for new in &new {
            check(new.odd("null"), old.clone(), 0, None);
            check(old.clone(), new.odd("hollow"), 0, None);
        }
    }
}

/// Every step of an old and a grown side with each other.
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn grown_every_pairing_works() {
    let lab = Lab::new();
    let mut sides = Vec::new();
    for lang in LANGS {
        for grown in [false, true] {
            for level in [0, 3] {
                sides.push(lab.side(lang, grown, level));
            }
        }
    }
    let mut failed = Vec::new();
    for heph in &sides {
        for plugin in &sides {
            let run = lab.run(heph, plugin);
            if run.code != Some(0) || run.trace != trace(heph, plugin) {
                failed.push(format!("{heph:?}\n{plugin:?}\n{run:?}"));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// SIGSEGV, and SIGBUS under its number on Linux or macOS.
const BAD_READ: [i32; 2] = [11, if cfg!(target_os = "macos") { 10 } else { 7 }];

/// The controls: a side that reads an added function without a look at the
/// table's `size` dies on a peer without it, and works with one that has it. So
/// the pairings above would have died of such a mistake.
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn grown_reader_without_the_size_check_dies() {
    let lab = Lab::new();
    let [old, new] = [false, true].map(|grown| lab.sides(grown));
    // Which side is broken, how, and the line that is then never written.
    for (broken_heph, broken, missing) in [
        (true, "broken-port", "fd in the plugin's port"),
        (true, "broken-future", "progress"),
        (false, "broken-port", "read:"),
        (false, "broken-waker", "pending"),
    ] {
        for broken in new.each_ref().map(|side| side.odd(broken)) {
            let run = |peer: &Side| match broken_heph {
                true => (lab.run(&broken, peer), trace(&broken, peer)),
                false => (lab.run(peer, &broken), trace(peer, &broken)),
            };
            // Every language's tables have to end where nothing can be read.
            for old in &old {
                let (dead, expected) = run(old);
                let before = expected.split(missing).next().expect("its first part");
                assert!(
                    dead.signal.is_some_and(|signal| BAD_READ.contains(&signal))
                        && dead.trace == before,
                    "{broken:?}\n{old:?}\n{dead:?}\n{before}"
                );
            }
            for new in &new {
                let (alive, expected) = run(new);
                assert_eq!(
                    (alive.code, alive.trace.as_str()),
                    (Some(0), expected.as_str()),
                    "{broken:?}\n{new:?}"
                );
            }
        }
    }
}
