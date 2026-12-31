//! Works on the schema of the checkout around the current directory, below `cargo run -p protogen --`:
//! - `check` reads and checks it, `protocol/marks.txt`, the converters' vectors and the ledger with it;
//! - `lines <number>` prints what that number's digest covers;
//! - `seal` rewrites the ledger's digest and the golden of every number that `origin/master` does
//!   not have yet. Run it after each change to such a number, and review the golden's diff;
//! - `generate` writes the protocol's Rust code and the toy's, which are in no commit. `gen` runs it.
//!   Run `gen` after each change to a schema or to the generator, and after `seal`, because it
//!   refuses a ledger that is not up to date;
//! - `frozen <tree>` compares with the tree this checkout was branched off and fails when something
//!   merged was changed. `scripts/protocol-frozen.sh` finds that tree and runs it.

use anyhow::{Context, bail};
use protogen::{digest, frozen, generate, load, read_schema, seal, vectors};
use std::io::Write as _;
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let root = std::env::current_dir().context("finding the current directory")?;
    let root = root
        .ancestors()
        .find(|dir| dir.join("proto/protocol").is_dir())
        .context("no directory above this one has proto/protocol")?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["check"] => load(root).map(|_| ()),
        ["lines", number] => {
            let number = number
                .parse()
                .with_context(|| format!("reading the number `{number}`"))?;
            let protocol = read_schema(root)?.protocol;
            let vectors = vectors::read(&root.join(vectors::REVS), &protocol)?;
            let lines = digest::lines(&protocol, &vectors.hashes, number);
            std::io::stdout()
                .write_all(lines.concat().as_bytes())
                .context("printing the lines")
        }
        ["seal"] => {
            let left = seal::seal(root, seal::published(root)?)?;
            let left: String = left
                .0
                .iter()
                .map(|what| format!("left: {what}\n"))
                .collect();
            std::io::stdout()
                .write_all(left.as_bytes())
                .context("printing what is left to do")
        }
        ["generate"] => {
            let mut out = String::new();
            for path in generate::checkout(root)? {
                out.push_str(&format!("protogen: wrote {path}\n"));
            }
            std::io::stdout()
                .write_all(out.as_bytes())
                .context("printing what was written")
        }
        ["frozen", master] => report(&frozen::compare(Path::new(master), root)?),
        _ => bail!("usage: protogen check | lines <number> | seal | generate | frozen <tree>"),
    }
}

/// Prints what `frozen` found, for GitHub as annotations too.
fn report(found: &frozen::Report) -> anyhow::Result<()> {
    const SHOWN: usize = 40;
    let github = std::env::var_os("GITHUB_ACTIONS").is_some();
    let mut out = String::new();
    let ledger = protogen::LEDGER;
    if found.merged == 0 {
        out.push_str(&format!(
            "protocol-frozen: {ledger} has no merged number, so there is nothing to compare with\n"
        ));
    }
    for line in &found.exceptions {
        out.push_str(&format!("new exception, for the owner to decide: {line}\n"));
        if github {
            out.push_str(&format!(
                "::warning title=Plugin protocol::A new exception, which only the owner decides: {line}\n"
            ));
        }
    }
    for b in found.breaks.iter().take(SHOWN) {
        out.push_str(&format!("{b}\n"));
        if github {
            out.push_str(&format!(
                "::error title=Plugin protocol,file={},line={}::{}. Instead: {}\n",
                b.file.display(),
                b.line,
                // One annotation is one line, and `%` is its escape.
                b.rule.replace('%', "%25").replace('\n', "%0A"),
                b.instead
            ));
        }
    }
    let more = found.breaks.len().saturating_sub(SHOWN);
    if more > 0 {
        out.push_str(&format!("and {more} more\n"));
    }
    std::io::stdout()
        .write_all(out.as_bytes())
        .context("printing what was found")?;
    if !found.breaks.is_empty() {
        bail!(
            "{} of what is merged, up to number {}, was changed",
            found.breaks.len(),
            found.merged
        );
    }
    Ok(())
}
