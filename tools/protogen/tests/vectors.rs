//! What a converter does is in its number's digest, and nothing about it can be forgotten. The toy
//! protocol has one converter, number 5's. [`with_the_next_number`] adds another converter to a copy
//! of the real protocol.

mod common;

use common::{TOY, checkout, read, root, with};
use protogen::vectors::{self, REVS};
use protogen::{LEDGER, digest, frozen, generate, seal};
use std::path::Path;

const DEF: &str = "heph-vectors 1\n\nup Def\nin -\nout -\n\ndown Def\nin -\nout -\n";
const RECORD: &str = "give it examples in `crates/plugin-abi/src/protocol/converters_tests.rs`, record them with \
     `HEPH_VECTORS_UPDATE=1 cargo test -p plugin-abi --lib converters`, then run `cargo run -p protogen -- seal`";

/// A converter's file, as far as `protogen` looks into it.
const LAWS: &str = "mod tests {\n    #[test]\n    fn down_up_is_identity() {}\n\n    #[test]\n    fn up_down_is_identity() {}\n}\n";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create the directory");
    std::fs::write(path, text).expect("write");
}

/// What is wrong with these files, and the toy's lines of number 5 with them.
fn toy(files: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, text) in files {
        write(&dir.path().join(name), text);
    }
    let toy = read(TOY).expect("the toy protocol");
    let vectors = vectors::read(dir.path(), &toy).expect("they are read");
    let mut lines = digest::lines(&toy, &vectors.hashes, 5);
    lines.retain(|line| line.starts_with("converter "));
    (vectors.wrong.0, lines)
}

#[test]
fn the_hash_of_the_file_is_a_line() {
    let (wrong, lines) = toy(&[("r0005.vectors", DEF), ("r0005.rs", LAWS)]);
    assert_eq!(wrong, [""; 0]);
    // As `shasum -a 256` gives it.
    let sha256 = "e20e3811ccebe79a99b9184704af37e9efd907890c6063e04e5b6774960243a8";
    assert_eq!(lines, [format!("converter sha256={sha256}\n")]);
}

#[test]
fn a_converter_without_vectors_is_refused() {
    let what = "r0005.vectors: number 5 has a converter, and nothing records what it does";
    let missing = (vec![format!("{what}: {RECORD}")], Vec::new());
    assert_eq!(toy(&[("r0005.rs", LAWS)]), missing);

    let up_alone = "heph-vectors 1\n\nup Def\nin -\nout -\n";
    let what = "r0005.vectors: nothing records what the converter does for `down Def`";
    let (wrong, _) = toy(&[("r0005.vectors", up_alone), ("r0005.rs", LAWS)]);
    assert_eq!(wrong, [format!("{what}: {RECORD}")]);
}

#[test]
fn a_converter_without_its_laws_is_refused() {
    let left = |rs: &str| {
        let (wrong, lines) = toy(&[("r0005.vectors", DEF), ("r0005.rs", rs)]);
        // The tests are no part of what is frozen.
        assert_eq!(lines.len(), 1);
        wrong
    };
    let says = |law: &str, what: &str| {
        format!(
            "r0005.rs: number 5's converter has no test `{law}`: {what}; `r0002.rs` has one to copy from"
        )
    };
    let down_up = says(
        "down_up_is_identity",
        "converted up and down again, each old value has to be what it was",
    );
    let up_down = says(
        "up_down_is_identity",
        "converted down and up again, each new value has to be what it was",
    );
    assert_eq!(left(""), [down_up.clone(), up_down.clone()]);
    let (wrong, _) = toy(&[("r0005.vectors", DEF)]);
    assert_eq!(
        wrong,
        [down_up.clone(), up_down.clone()],
        "there is no file"
    );

    // What is there under the name, and does not run.
    for (old, new) in [
        ("#[test]\n    fn up_down", "fn up_down"),
        ("#[test]\n    fn up_down", "// #[test]\n    fn up_down"),
        (
            "#[test]\n    fn up_down",
            "#[test]\n    #[ignore = \"slow\"]\n    fn up_down",
        ),
        ("fn up_down_is_identity(", "fn up_down_is_identity_too("),
    ] {
        let wrong = left(&with(LAWS, &[(old, new)]));
        assert_eq!(wrong, std::slice::from_ref(&up_down), "{new}");
    }
    let new = "fn down_up_was_identity";
    let laws = with(LAWS, &[("fn down_up_is_identity", new)]);
    assert_eq!(left(&laws), [down_up]);
}

#[test]
fn vectors_without_a_converter_are_refused() {
    let (wrong, _) = toy(&[
        ("r0005.vectors", DEF),
        ("r0005.rs", LAWS),
        ("r0004.vectors", DEF),
    ]);
    assert_eq!(
        wrong,
        [
            "r0004.vectors: no number has a converter that this file would record: delete it, or put the converter's `until` and `since` back into the schema"
        ]
    );
}

/// The real protocol at `root` with one more number, which changes a field.
fn with_the_next_number(root: &Path) -> u32 {
    let records = root.join("proto/protocol/records.proto");
    let text = std::fs::read_to_string(&records).expect("read");
    let ledger = root.join(LEDGER);
    let lines = std::fs::read_to_string(&ledger).expect("read");
    let next = u32::try_from(lines.lines().count() + 1).expect("a number");
    let old = "  bytes source = 2;";
    let new = format!(
        "  bytes source = 2 [(heph.until) = {next}];\n  string origin = 9 [(heph.since) = {next}];"
    );
    write(&records, &with(&text, &[(old, &new)]));
    write(
        &ledger,
        &format!("{lines}{next} 0000000000000000 a source\n"),
    );
    next
}

/// The steps for a new converter, and what each edit afterwards runs into.
#[test]
fn a_number_is_sealed_with_its_vectors() {
    let dir = checkout();
    let root = dir.path();
    let next = with_the_next_number(root);
    let merged = next - 1;
    let fails = || format!("{:#}", protogen::load(root).expect_err("refused"));

    // Without the generated code nothing can write the vectors.
    let left = seal::seal(root, merged).expect("sealed");
    assert_eq!(left.0.len(), 3, "the vectors and both laws: {left}");
    generate::checkout(root).expect("generated");
    let err = fails();
    assert!(left.0.iter().all(|left| err.contains(left)), "{err}");
    write(&root.join(format!("{REVS}/r{next:04}.rs")), LAWS);

    let name = format!("{REVS}/r{next:04}.vectors");
    let file = root.join(&name);
    let text = with(
        DEF,
        &[("up Def", "up InputEntry"), ("down Def", "down InputEntry")],
    );
    write(&file, &text);
    let err = fails();
    assert!(
        err.contains(&format!(
            "number {next}: its elements and its converter's vectors"
        )),
        "{err}"
    );
    let err = generate::checkout(root)
        .expect_err("not sealed")
        .to_string();
    assert!(err.contains("protogen -- seal"), "{err}");
    assert_eq!(seal::seal(root, merged).expect("sealed").0, [""; 0]);
    protogen::load(root).expect("it fits");
    let golden = std::fs::read_to_string(root.join(seal::golden(next))).expect("the golden");
    assert!(golden.contains("\nfield InputEntry.9 ") && golden.starts_with("converter sha256="));

    // Merged as it is, and then edited.
    let master = tempfile::tempdir().expect("tempdir");
    copy(root, master.path());
    let breaks = || {
        frozen::compare(master.path(), root)
            .expect("compared")
            .breaks
    };
    assert_eq!(breaks(), []);
    write(
        &file,
        &with(
            &text,
            &[(
                "down InputEntry\nin -\nout -",
                "down InputEntry\nin -\nrefuse malformed",
            )],
        ),
    );
    let found: Vec<_> = breaks().iter().map(ToString::to_string).collect();
    assert_eq!(
        found,
        [format!(
            "{name}:9: what a merged converter does never changes\n    \
             instead: leave it as it is, and give what you add a feature with `since` the next number; \
             what has to change is retired with `until` and replaced at the next number, with a converter"
        )]
    );
    assert!(fails().contains("something merged was changed"));
}

fn copy(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("list") {
        let entry = entry.expect("an entry");
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir(&to).expect("create");
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}

/// Number 1 changed nothing that was there, so it has no converter, and its digest is what it was.
#[test]
fn number_1_has_none() {
    let protocol = protogen::read_schema(&root()).expect("the schema").protocol;
    assert_eq!(protogen::reshape::functions(&protocol, 1), [""; 0]);
}
