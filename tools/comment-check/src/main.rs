//! Checks the comments of this repository against `.claude/writing.md`.
//!
//! ```text
//! comment-check                       check every file that is not pending
//! comment-check <path>...             check these files or directories, pending or not
//! comment-check --same-code <base> [<path>...]
//!                                     fail if anything but comments differs from <base>
//! ```
//!
//! It finds only what a program can find for certain: a spec ID, a bare PR number, a date, a
//! reference to a design doc. Whether a comment is clear is for a reviewer.

mod lex;
mod rules;
mod same;

use anyhow::{Context, bail};
use lex::Lang;
use std::path::Path;
use std::process::{Command, ExitCode};

/// Paths whose comments still break the rules, one prefix per line. The list only shrinks.
const PENDING: &str = "tools/comment-check/pending.txt";

/// Files whose text is not ours to edit: vendored, generated, recorded, or held by
/// `scripts/protocol-frozen.sh`. The rest are inputs of tests, where a comment is data.
const EXEMPT: &[&str] = &[
    "/generated/",
    "/recorded/",
    "/testdata/",
    "/fixture/",
    "crates/plugin-abi/include/",
    "crates/plugin-abi/protocol/",
    "crates/plugin-abi/tests/toy/",
    "crates/plugin-runtime/tests/old_sources/",
    "crates/vendored-",
    "proto/protocol/hello.proto",
    "tools/comment-check/",
    "tools/protogen/tests/toy/",
];

fn main() -> anyhow::Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Every path is from the root of the repository, the arguments too.
    let root = git(&["rev-parse", "--show-toplevel"])?;
    std::env::set_current_dir(root.trim()).with_context(|| format!("entering {root}"))?;
    let ok = match args.as_slice() {
        ["--same-code", base, only @ ..] => same_code(base, only)?,
        [] => check(&[])?,
        paths if paths.iter().all(|p| !p.starts_with('-')) => check(paths)?,
        _ => bail!("usage: comment-check [--same-code <base>] [<path>...]"),
    };
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn git(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?}"))?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    String::from_utf8(out.stdout).with_context(|| format!("reading what git {args:?} printed"))
}

fn exempt(path: &str) -> bool {
    EXEMPT.iter().any(|part| {
        if part.starts_with('/') {
            path.contains(part)
        } else {
            path.starts_with(part)
        }
    })
}

/// Whether `path` is `prefix` or a file below it.
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix.trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn check(only: &[&str]) -> anyhow::Result<bool> {
    let files = git(&["ls-files", "--cached", "--others", "--exclude-standard"])?;
    let list = match std::fs::read_to_string(PENDING) {
        Ok(list) => list,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("reading {PENDING}")),
    };
    let pending: Vec<&str> = list.lines().filter(|l| !l.is_empty()).collect();
    let rules = rules::Rules::new()?;
    let mut found = 0usize;
    let mut checked = 0usize;
    for path in files.lines() {
        let Some(lang) = Lang::of(path) else { continue };
        let skipped = if only.is_empty() {
            pending.iter().any(|p| under(path, p))
        } else {
            !only.iter().any(|p| under(path, p))
        };
        if exempt(path) || skipped || !Path::new(path).is_file() {
            continue;
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        checked += 1;
        for finding in rules.check(&text, lang) {
            found += 1;
            println!("{path}:{}: {}", finding.line, finding.what);
        }
    }
    for gone in pending
        .iter()
        .filter(|p| !files.lines().any(|f| under(f, p)))
    {
        found += 1;
        println!("{PENDING}: `{gone}` names no file, so remove it");
    }
    if checked == 0 && !only.is_empty() {
        bail!("no file to check under {only:?}: a path is from the root of the repository");
    }
    if found > 0 {
        println!("{found} found. The rules, and what to write instead: .claude/writing.md");
    }
    Ok(found == 0)
}

fn same_code(base: &str, only: &[&str]) -> anyhow::Result<bool> {
    let merge_base = git(&["merge-base", base, "HEAD"])?;
    let merge_base = merge_base.trim();
    let changed = git(&["diff", "--name-status", "--no-renames", merge_base])?;
    let mut ok = true;
    let mut compared = 0usize;
    for line in changed.lines() {
        let Some((status, path)) = line.split_once('\t') else {
            continue;
        };
        if !only.is_empty() && !only.iter().any(|p| under(path, p)) {
            continue;
        }
        let Some(lang) = Lang::of(path) else {
            println!("not compared: {path}");
            continue;
        };
        if status != "M" {
            println!("{path}: added or removed");
            ok = false;
            continue;
        }
        let old = git(&["show", &format!("{merge_base}:{path}")])?;
        let new = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        compared += 1;
        match same::compare(&old, &new, lang) {
            Ok(texts) => {
                for text in texts {
                    println!("text: {path}:{}: {} -> {}", text.line, text.old, text.new);
                }
            }
            Err(differs) => {
                ok = false;
                println!(
                    "{path}:{}: the code differs: {} -> {}",
                    differs.line, differs.old, differs.new
                );
            }
        }
    }
    println!("compared {compared} files with {merge_base}");
    Ok(ok)
}
