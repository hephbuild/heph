//! Rewrites what is derived from the schema for a number that is not merged yet: its line in
//! `protocol/ledger.txt` and the golden with its lines. One command does both, so that they always
//! agree.

use crate::ledger::Ledger;
use crate::vectors::{self, REVS};
use crate::{LEDGER, Problems, digest, read_schema};
use anyhow::{Context, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The branch whose ledger is published.
const PUBLISHED: &str = "origin/master";

/// Where the lines of a number stand, below the checkout.
pub fn golden(number: u32) -> PathBuf {
    PathBuf::from(format!("tools/protogen/tests/number-{number}.lines"))
}

/// The highest number on `origin/master` as this checkout knows it, 0 when that has no ledger.
pub fn published(root: &Path) -> anyhow::Result<u32> {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .with_context(|| format!("running `git {}`", args.join(" ")))
    };
    // Without the branch nothing can tell a merged number from an open one.
    let branch = git(&["rev-parse", "--verify", "--quiet", PUBLISHED])?;
    ensure!(
        branch.status.success(),
        "there is no `{PUBLISHED}` here, so nothing says which numbers are merged; run `git fetch origin`"
    );
    let tree = git(&["ls-tree", "--name-only", "--full-tree", PUBLISHED, LEDGER])?;
    ensure!(
        tree.status.success(),
        "`git ls-tree {PUBLISHED}` failed: {}",
        String::from_utf8_lossy(&tree.stderr).trim()
    );
    if tree.stdout.is_empty() {
        return Ok(0);
    }
    let ledger = git(&["cat-file", "blob", &format!("{PUBLISHED}:{LEDGER}")])?;
    ensure!(
        ledger.status.success(),
        "`git cat-file` of {LEDGER} on {PUBLISHED} failed: {}",
        String::from_utf8_lossy(&ledger.stderr).trim()
    );
    let text = String::from_utf8(ledger.stdout)
        .with_context(|| format!("reading {LEDGER} of {PUBLISHED}"))?;
    let ledger =
        Ledger::parse(&text).with_context(|| format!("reading {LEDGER} of {PUBLISHED}"))?;
    Ok(ledger.newest())
}

/// Rewrites the digest and the golden of every number above `published`. Does not go through
/// [`load`](crate::load): that refuses the stale line this repairs. Titles are kept, and a new
/// number's line is written by hand first, with any digest.
///
/// Gives what [`load`](crate::load) still refuses afterwards. A new converter is sealed twice. The
/// first time it has no vectors, because only the code generated after that seal can record them.
/// The second time it has them.
pub fn seal(root: &Path, published: u32) -> anyhow::Result<Problems> {
    let protocol = read_schema(root)?.protocol;
    let path = root.join(LEDGER);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading the ledger at {}", path.display()))?;
    let mut ledger = Ledger::parse(&text).with_context(|| format!("reading {}", path.display()))?;
    if ledger.newest() != protocol.top {
        bail!(
            "the schema goes up to number {}, and {LEDGER} to {}",
            protocol.top,
            ledger.newest()
        );
    }
    if ledger.newest() <= published {
        bail!(
            "number {published} is on {PUBLISHED}, and a merged number never changes: \
             give what you added a feature or `since` with the next number"
        );
    }
    let vectors = vectors::read(&root.join(REVS), &protocol)?;
    let mut previous = digest::ZERO;
    for entry in &mut ledger.0 {
        if entry.number > published {
            let lines = digest::lines(&protocol, &vectors.hashes, entry.number);
            entry.digest = digest::next(previous, &lines);
            let golden = root.join(golden(entry.number));
            std::fs::write(&golden, lines.concat())
                .with_context(|| format!("writing {}", golden.display()))?;
        }
        previous = entry.digest;
    }
    let text: String = ledger
        .0
        .iter()
        .map(|e| format!("{} {} {}\n", e.number, digest::hex(&e.digest), e.title))
        .collect();
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(vectors.wrong)
}
