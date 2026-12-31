//! The header itself: it compiles for every supported target and language
//! standard, its layout and its text are frozen, and the Rust declarations are
//! the same ones.

use super::raw::*;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;

const HEADER: &str = include_str!("../../include/heph_plugin.h");
const RULES: &str = include_str!("../../include/heph_plugin.rules.md");
const RAW: &str = include_str!("raw.rs");

fn root(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

/// Runs a compiler from the dev shell. A missing one fails the test: a skip
/// would read as a pass.
fn compile(compiler: &str, args: &[&str], file: &Path) {
    let out = Command::new(compiler)
        .args(args)
        .args(["-pedantic", "-Wall", "-Wextra", "-Werror"])
        .args(["-Wno-unused-command-line-argument", "-fsyntax-only"])
        .arg("-I")
        .arg(root("include"))
        .arg("-I")
        .arg(root("../../tools/c-layer/c"))
        .arg(file)
        .output()
        .unwrap_or_else(|e| panic!("cannot run {compiler} (use the devenv shell): {e}"));
    assert!(
        out.status.success(),
        "{compiler} {args:?} {}:\n{}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "arm64-apple-darwin",
];

/// The first header and a grown one compile under every supported standard of C
/// and C++, with the layout assertions of `layout.c`. The C ones run for all
/// three targets on every host. As C++, only the header alone does: the full
/// assertions need a C++ library, which only the host has.
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn header_compiles() {
    let layout = root("../../tools/c-layer/c/layout.c");
    let headers = [
        root("include/heph_plugin.h"),
        root("../../tools/c-layer/c/heph_plugin_2.h"),
    ];
    let clang = std::env::var("HEPH_CLANG").unwrap_or_else(|_| "clang".into());
    let mut compiles = 0;
    let mut run = |compiler: &str, args: &[&str], file: &Path| {
        compiles += 1;
        compile(&compiler.replace("clang", &clang), args, file);
    };
    for target in TARGETS {
        let base = ["-target", target, "-ffreestanding"];
        for header in &headers {
            run("clang", &[&base[..], &["-std=c99", "-xc"]].concat(), header);
            let cxx = ["-nostdinc++", "-std=c++11", "-xc++"];
            run("clang++", &[&base[..], &cxx].concat(), header);
        }
        for grown in ["-DFIRST", "-DGROWN"] {
            for std in ["-std=c11", "-std=c17", "-std=c23"] {
                run("clang", &[&base[..], &[std, grown]].concat(), &layout);
            }
        }
    }
    for grown in ["-DFIRST", "-DGROWN"] {
        for std in ["c++11", "c++14", "c++17", "c++20", "c++23"] {
            let std = format!("-std={std}");
            let quiet = ["-Wno-c99-extensions", "-Wno-c11-extensions"];
            run(
                "clang++",
                &[&[std.as_str(), grown, "-xc++"], &quiet[..]].concat(),
                &layout,
            );
        }
    }
    assert_eq!(compiles, 40);
}

/// The first version's layout, on whichever target this runs. `layout.c`
/// asserts the same numbers for C.
#[test]
fn layout_is_frozen() {
    assert_eq!((size_of::<HephMsg>(), align_of::<HephMsg>()), (48, 8));
    assert_eq!(
        [
            offset_of!(HephMsg, data),
            offset_of!(HephMsg, len),
            offset_of!(HephMsg, objs),
            offset_of!(HephMsg, nobjs),
            offset_of!(HephMsg, owner),
            offset_of!(HephMsg, release),
        ],
        [0, 8, 16, 24, 32, 40]
    );
    assert_eq!(
        [
            size_of::<HephWaker>(),
            size_of::<HephFuture>(),
            size_of::<HephPort>()
        ],
        [16; 3]
    );
    assert_eq!(
        [
            offset_of!(HephWaker, vt),
            offset_of!(HephFuture, vt),
            offset_of!(HephPort, vt)
        ],
        [8; 3]
    );
    assert_eq!(
        [
            offset_of!(HephWakerVt, size),
            offset_of!(HephWakerVt, clone),
            offset_of!(HephWakerVt, wake),
            offset_of!(HephWakerVt, wake_by_ref),
            offset_of!(HephWakerVt, drop),
            size_of::<HephWakerVt>(),
        ],
        [0, 8, 16, 24, 32, 40]
    );
    assert_eq!(
        [
            offset_of!(HephFutureVt, size),
            offset_of!(HephFutureVt, poll),
            offset_of!(HephFutureVt, cancel),
            offset_of!(HephFutureVt, drop),
            size_of::<HephFutureVt>(),
        ],
        [0, 8, 16, 24, 32]
    );
    assert_eq!(
        [
            offset_of!(HephPortVt, size),
            offset_of!(HephPortVt, call),
            offset_of!(HephPortVt, start),
            offset_of!(HephPortVt, release),
            size_of::<HephPortVt>(),
        ],
        [0, 8, 16, 24, 32]
    );
}

/// The rules name the number: "below the first version's (32 bytes)". It stays
/// when `heph_port_vt` grows, and `layout_is_frozen`'s size does not.
#[test]
fn first_port_size_is_frozen() {
    assert_eq!(crate::capi::port::FIRST_PORT_SIZE, 32);
    assert!(RULES.contains("below the first version's (32 bytes)"));
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Growing the header (a function at the end of a table, with its rules) is
/// the one edit that may change these numbers. Anything else breaks plugins
/// that are already built.
#[test]
fn header_is_frozen() {
    let changed = "changed; it is frozen";
    assert_eq!(
        fnv1a(HEADER),
        0x6813_f725_9c02_64f9,
        "heph_plugin.h {changed}"
    );
    assert_eq!(
        fnv1a(RULES),
        0xf8a8_4b21_eee2_45dd,
        "heph_plugin.rules.md {changed}"
    );
}

/// Drops comments and squeezes white space, so both texts can be cut at `;`,
/// `,` and braces.
fn squeeze(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("/*") {
        out.push_str(before);
        rest = after.split_once("*/").expect("a closed comment").1;
    }
    out.push_str(rest);
    let lines: Vec<&str> = out
        .lines()
        .map(|l| l.split_once("//").map_or(l, |(code, _)| code))
        .collect();
    lines
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `const heph_msg *req` to (`req`, `*const HephMsg`).
fn c_declaration(text: &str) -> (String, String) {
    let text = text.trim();
    let at = text.rfind(['*', ' ']).map_or(text.len(), |i| i + 1);
    let (ty, name) = text.split_at(at);
    let pointer = ty.contains('*');
    let constant = ty.contains("const ");
    let base = ty
        .replace("const ", "")
        .replace("struct ", "")
        .replace('*', "");
    let base = match base.trim() {
        "void" => "c_void",
        "uint8_t" => "u8",
        "uint32_t" => "u32",
        "uint64_t" => "u64",
        "int32_t" => "i32",
        "size_t" => "usize",
        "heph_msg" => "HephMsg",
        "heph_waker" => "HephWaker",
        "heph_future" => "HephFuture",
        "heph_port" => "HephPort",
        "heph_waker_vt" => "HephWakerVt",
        "heph_future_vt" => "HephFutureVt",
        "heph_port_vt" => "HephPortVt",
        other => panic!("unknown C type {other:?} in {text:?}"),
    };
    let ty = match (pointer, constant) {
        (true, true) => format!("*const {base}"),
        (true, false) => format!("*mut {base}"),
        (false, _) => base.to_string(),
    };
    (name.to_string(), ty)
}

/// `ret`, `args` to `unsafe extern "C" fn(name: type, …) -> ret`.
fn c_function(ret: &str, args: &str) -> String {
    let args: Vec<String> = args
        .split(',')
        .map(|a| {
            // `release` names no argument in its own struct.
            let a = if a.trim() == "struct heph_msg *" {
                "struct heph_msg *arg"
            } else {
                a
            };
            let (name, ty) = c_declaration(a);
            format!("{name}: {ty}")
        })
        .collect();
    let ret = match ret.trim() {
        "void" => String::new(),
        other => format!(" -> {}", c_declaration(&format!("{other} r")).1),
    };
    format!("unsafe extern \"C\" fn({}){ret}", args.join(", "))
}

/// The members of a C struct, in order, as `name: type` in Rust.
fn c_members(header: &str, open: &str) -> Vec<String> {
    let body = header
        .split_once(open)
        .unwrap_or_else(|| panic!("no {open:?}"))
        .1;
    let body = body.split_once('}').expect("a closed struct").0;
    body.split(';')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|member| match member.split_once("(*") {
            Some((ret, rest)) => {
                let (name, args) = rest.split_once(")(").expect("a function pointer");
                let f = c_function(ret, args.trim_end_matches(')'));
                // Only a message's `release` may be NULL.
                match open.contains("typedef") {
                    true => format!("{name}: Option<{f}>"),
                    false => format!("{name}: {f}"),
                }
            }
            None => {
                let (name, ty) = c_declaration(member);
                format!("{name}: {ty}")
            }
        })
        .collect()
}

/// The members of a Rust struct, in order.
fn rust_members(raw: &str, name: &str) -> Vec<String> {
    let body = raw
        .split_once(&format!("pub struct {name} {{"))
        .expect(name)
        .1;
    let body = body.split_once('}').expect("a closed struct").0;
    body.split("pub ")
        .map(|m| m.trim().trim_end_matches(','))
        .filter(|m| !m.is_empty())
        .map(|m| m.replace("( ", "(").replace(", )", ")"))
        .collect()
}

/// `raw.rs` declares what the header declares: every member, argument, type,
/// constness, order and constant.
#[test]
fn rust_matches_the_header() {
    let (header, raw) = (squeeze(HEADER), squeeze(RAW));
    for (open, name) in [
        ("typedef struct heph_msg {", "HephMsg"),
        ("typedef struct heph_waker {", "HephWaker"),
        ("typedef struct heph_future {", "HephFuture"),
        ("typedef struct heph_port {", "HephPort"),
        ("struct heph_waker_vt {", "HephWakerVt"),
        ("struct heph_future_vt {", "HephFutureVt"),
        ("struct heph_port_vt {", "HephPortVt"),
    ] {
        let c = c_members(&header, open);
        assert!(c.len() >= 2, "{name}: {c:?}");
        assert_eq!(c, rust_members(&raw, name), "{name}");
    }

    let (_, entry) = header
        .split_once("int32_t heph_plugin_connect(")
        .expect("entry");
    let entry = c_function("int32_t", entry.split_once(')').expect("closed").0);
    let rust = raw.replace("( ", "(").replace(", )", ")");
    assert!(
        rust.contains(&format!("pub type HephPluginConnect = {entry};")),
        "{entry}"
    );

    let constants: Vec<(String, i32)> = HEADER
        .lines()
        .filter_map(|l| l.strip_prefix("#define HEPH_"))
        .filter(|l| !l.starts_with("HAS(") && !l.starts_with("PLUGIN_H"))
        .map(|l| {
            let mut words = l.split_whitespace();
            let name = words.next().expect("a name").to_string();
            let value = words.next().expect("a value").trim_matches(['(', ')']);
            (name, value.parse().expect("a number"))
        })
        .collect();
    assert_eq!(constants.len(), 6);
    for (name, value) in constants {
        assert!(
            raw.contains(&format!("pub const HEPH_{name}: i32 = {value};")),
            "HEPH_{name}"
        );
    }
}

/// So does the growth tests' `raw_2.rs`, for the grown header. An added function
/// may be NULL.
#[test]
fn grown_rust_matches_the_grown_header() {
    let read = |path| std::fs::read_to_string(root(path)).expect("a file of tools/c-layer");
    let grown = squeeze(&read("../../tools/c-layer/c/heph_plugin_2.h"));
    let raw = squeeze(&read("../../tools/c-layer/rs/growth/raw_2.rs"));
    let first = squeeze(HEADER);
    for (open, name, added) in [
        ("typedef struct heph_waker {", "HephWaker", 0),
        ("typedef struct heph_future {", "HephFuture", 0),
        ("typedef struct heph_port {", "HephPort", 0),
        ("struct heph_waker_vt {", "HephWakerVt", 1),
        ("struct heph_future_vt {", "HephFutureVt", 1),
        ("struct heph_port_vt {", "HephPortVt", 1),
    ] {
        let (old, mut c) = (c_members(&first, open), c_members(&grown, open));
        assert_eq!(c.len(), old.len() + added, "{name}");
        assert_eq!(c[..old.len()], old, "{name}");
        for member in &mut c[old.len()..] {
            let (name, f) = member.split_once(": ").expect("a type");
            *member = format!("{name}: Option<{f}>");
        }
        assert_eq!(c, rust_members(&raw, name), "{name}");
    }
}

/// Growth, for a Rust reader the optimiser has worked on: an added member is
/// found in a grown table, absent from an old one and where it is NULL, and
/// nothing past `size` is read (the next page cannot be).
#[test]
#[cfg_attr(miri, ignore = "starts processes")]
fn grown_rust_reader_when_optimised() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    for level in 0..=3 {
        let bin = dir.path().join(format!("reader{level}"));
        let built = Command::new(&rustc)
            .args(["--edition=2024", "-Adead_code", "-C"])
            .arg(format!("opt-level={level}"))
            .arg("-o")
            .arg(&bin)
            .arg(root("../../tools/c-layer/rs/reader.rs"))
            .output()
            .unwrap_or_else(|e| panic!("cannot run {rustc}: {e}"));
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let ran = Command::new(&bin).output().expect("run the reader");
        assert!(
            ran.status.success() && ran.stdout == b"read 4 tables\n",
            "opt-level {level}: {ran:?}"
        );
    }
}
