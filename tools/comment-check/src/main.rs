//! Checks the comments of this repository against `.claude/writing.md`.
//!
//! ```text
//! comment-check                       check every file
//! comment-check <path>...             check these files or directories
//! comment-check --same-code <base> [<path>...]
//!                                     fail if anything but comments differs from <base>
//! ```
//!
//! It finds only what a program can find for certain: a spec ID, a bare PR number, a date, a
//! reference to a design doc. Whether a comment is clear is for a reviewer.
//!
//! It reads the docs too, and finds a link that leads to nothing. For a doc, `--same-code` fails if
//! a code block differs, and prints each heading that differs and the inline code that is gone.

mod lex;
mod markdown;
mod rules;
mod same;

use anyhow::{Context, bail};
use lex::Lang;
use markdown::Markdown;
use rules::Finding;
use std::path::Path;
use std::process::{Command, ExitCode};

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

/// Whether `path` is a doc of heph. The files for Claude are not: they cite IDs and PRs to say
/// what a comment may not hold.
fn is_doc(path: &str) -> bool {
    let not_docs = [".claude/", ".github/", "CLAUDE.md", "CLA.md"];
    path.ends_with(".md") && !not_docs.iter().any(|part| path.starts_with(part))
}

/// The links of the doc `path` to a file or a heading that is not there.
fn dead_links(markdown: &Markdown, path: &str, text: &str) -> anyhow::Result<Vec<Finding>> {
    let mut dead = Vec::new();
    let dir = Path::new(path).parent().unwrap_or(Path::new(""));
    for (line, link) in markdown.links(text) {
        let (file, anchor) = link.split_once('#').unwrap_or((&link, ""));
        let target = match file.strip_prefix('/') {
            _ if file.is_empty() => Path::new(path).to_owned(),
            Some(from_root) => Path::new(from_root).to_owned(),
            None => dir.join(file),
        };
        let is_dead = if !target.exists() {
            true
        } else if anchor.is_empty() || target.extension().is_none_or(|e| e != "md") {
            false
        } else {
            let text = std::fs::read_to_string(&target)
                .with_context(|| format!("reading {}", target.display()))?;
            !markdown.anchors(&text).contains(anchor)
        };
        if is_dead {
            dead.push(Finding {
                line,
                what: format!("a link to nothing: {link}"),
            });
        }
    }
    Ok(dead)
}

fn check(only: &[&str]) -> anyhow::Result<bool> {
    let files = git(&["ls-files", "--cached", "--others", "--exclude-standard"])?;
    let rules = rules::Rules::new()?;
    let markdown = Markdown::new()?;
    let mut found = 0usize;
    let mut checked = 0usize;
    for path in files.lines() {
        let lang = Lang::of(path);
        if lang.is_none() && !is_doc(path) {
            continue;
        }
        let asked = only.is_empty() || only.iter().any(|p| under(path, p));
        if exempt(path) || !asked || !Path::new(path).is_file() {
            continue;
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        checked += 1;
        let findings = match lang {
            Some(lang) => rules.check(&text, lang),
            None => {
                let mut findings = rules.check_doc(&markdown.prose(&text));
                findings.extend(dead_links(&markdown, path, &text)?);
                findings
            }
        };
        for finding in findings {
            found += 1;
            println!("{path}:{}: {}", finding.line, finding.what);
        }
    }
    if checked == 0 {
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
    let mut files = 0usize;
    let markdown = Markdown::new()?;
    for line in changed.lines() {
        let Some((status, path)) = line.split_once('\t') else {
            continue;
        };
        if !only.is_empty() && !only.iter().any(|p| under(path, p)) {
            continue;
        }
        let lang = Lang::of(path);
        if lang.is_none() && !is_doc(path) {
            println!("not compared: {path}");
            continue;
        }
        if status != "M" {
            println!("{path}: added or removed");
            ok = false;
            continue;
        }
        let old = git(&["show", &format!("{merge_base}:{path}")])?;
        let new = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        files += 1;
        let compared = match lang {
            Some(lang) => same::compare(&old, &new, lang),
            None => markdown.compare(&old, &new),
        };
        match compared {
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
    println!("compared {files} files with {merge_base}");
    Ok(ok)
}
