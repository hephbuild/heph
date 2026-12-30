//! The digest's lines, and the ledger's files.

mod common;

use common::{TOY, checkout, read, root, with};
use protogen::ledger::{Exception, Ledger};
use protogen::{check, digest, seal};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

fn converters() -> BTreeMap<u32, [u8; 32]> {
    BTreeMap::from([(5, [0xab; 32])])
}

/// Each form a line can take. The format is frozen: a change here is a change to every digest.
#[test]
fn toy_lines_golden() {
    let toy = read(TOY).expect("the toy protocol");
    let mut text = String::new();
    for number in 1..=toy.top {
        text.push_str(&format!("# {number}\n"));
        text.push_str(&digest::lines(&toy, &converters(), number).concat());
    }
    assert_eq!(text, include_str!("toy/toy.lines"));
}

/// Every line of number 1: the op table, each message, field, value and feature. The schema, the
/// golden and the ledger's line say the same. While number 1 is not on `origin/master`,
/// `cargo run -p protogen -- seal` rewrites the last two; after that none of the three changes.
#[test]
fn lines_golden() {
    let golden = include_str!("number-1.lines");
    let protocol = protogen::read_schema(&root()).expect("the schema").protocol;
    let lines = digest::lines(&protocol, &BTreeMap::new(), 1);
    // Not `assert_eq!`, which would print both texts whole.
    let was: BTreeSet<&str> = golden.split_inclusive('\n').collect();
    let is: BTreeSet<&str> = lines.iter().map(String::as_str).collect();
    let gone: Vec<_> = was.difference(&is).collect();
    let new: Vec<_> = is.difference(&was).collect();
    assert!(
        gone.is_empty() && new.is_empty(),
        "gone: {gone:#?}\nnew: {new:#?}"
    );
    assert!(golden == lines.concat(), "the golden's lines are sorted");

    let ledger = Ledger::parse(include_str!(
        "../../../crates/plugin-abi/protocol/ledger.txt"
    ))
    .expect("the ledger");
    assert_eq!(
        digest::hex(&ledger.0.first().expect("number 1").digest),
        digest::hex(&digest::next(digest::ZERO, &lines)),
        "the ledger's line of number 1"
    );
}

/// What `protogen check` and a generator go through.
#[test]
fn matches_the_schema() {
    protogen::load(&root()).expect("the ledger fits the schema");
}

/// The newest number of this checkout.
fn newest() -> u32 {
    let schema = protogen::load(&root()).expect("the ledger fits the schema");
    schema.protocol.top
}

/// An open number that was edited is refused until it is sealed, which rewrites the golden and the
/// line and keeps the title. Sealing twice changes nothing.
#[test]
fn seal_repairs_a_stale_number() {
    let dir = checkout();
    let read = |file: &Path| std::fs::read_to_string(dir.path().join(file)).expect("read");
    let (line, golden) = (read(Path::new(protogen::LEDGER)), read(&seal::golden(1)));
    seal::seal(dir.path(), 0).expect("seal");
    assert_eq!(read(Path::new(protogen::LEDGER)), line);
    assert!(read(&seal::golden(1)) == golden);

    let records = dir.path().join("proto/protocol/records.proto");
    let text = std::fs::read_to_string(&records).expect("read");
    let text = with(&text, &[("  bytes source = 2;", "  string source = 2;")]);
    std::fs::write(&records, text).expect("write");
    let err = protogen::load(dir.path()).expect_err("the line is stale");
    assert!(format!("{err:#}").contains("protogen -- seal"), "{err:#}");

    let err = seal::seal(dir.path(), newest()).expect_err("every number is merged");
    assert!(
        err.to_string().contains("a merged number never changes"),
        "{err}"
    );
    assert_eq!(
        read(Path::new(protogen::LEDGER)),
        line,
        "nothing was written"
    );

    seal::seal(dir.path(), 0).expect("seal");
    protogen::load(dir.path()).expect("the line is right again");
    let after = read(Path::new(protogen::LEDGER));
    assert_ne!(after, line);
    let titles = |ledger: &str| -> Vec<String> {
        let titles = ledger.lines().map(|l| l.splitn(3, ' ').skip(2).collect());
        titles.collect()
    };
    assert_eq!(titles(&after), titles(&line));
    assert!(read(&seal::golden(1)).contains("field InputEntry.2 name=source type=string "));
}

/// What counts as merged is the ledger of `origin/master`, and without that branch nothing does.
#[test]
fn published_is_what_origin_master_has() {
    let dir = checkout();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    let err = seal::published(dir.path()).expect_err("there is no origin/master");
    assert!(err.to_string().contains("git fetch origin"), "{err}");

    git(&["add", "buf.yaml"]);
    git(&["commit", "-q", "-m", "no ledger yet"]);
    git(&["update-ref", "refs/remotes/origin/master", "HEAD"]);
    assert_eq!(seal::published(dir.path()).expect("published"), 0);

    git(&["add", "."]);
    git(&["commit", "-q", "-m", "the ledger"]);
    assert_eq!(
        seal::published(dir.path()).expect("published"),
        0,
        "HEAD does not count"
    );
    git(&["update-ref", "refs/remotes/origin/master", "HEAD"]);
    assert_eq!(seal::published(dir.path()).expect("published"), newest());
}

#[test]
fn an_empty_default_is_a_dash() {
    let toy = read(&with(TOY, &[("{\\\"done\\\": true}", "{}")])).expect("the toy protocol");
    let lines = digest::lines(&toy, &BTreeMap::new(), 2).concat();
    assert!(lines.contains("fallback=default:-\n"), "{lines}");
}

fn ledger_of(schema: &str) -> Ledger {
    let toy = read(schema).expect("the toy protocol");
    let mut previous = digest::ZERO;
    let mut text = String::new();
    for number in 1..=toy.top {
        previous = digest::next(previous, &digest::lines(&toy, &converters(), number));
        text.push_str(&format!(
            "{number} {} toy {number}\n",
            digest::hex(&previous)
        ));
    }
    Ledger::parse(&text).expect("a ledger")
}

/// Each thing the digest covers changes it, from the number that has it on.
#[test]
fn digest_covers_each_attribute() {
    let before = ledger_of(TOY);
    let changes: &[(u32, &str, &str)] = &[
        (1, "string hash = 1;", "string hash = 7;"),
        (1, "string hash = 1;", "string hash2 = 1;"),
        (1, "string hash = 1;", "bytes hash = 1;"),
        (1, "string hash = 1;", "repeated string hash = 1;"),
        (1, "string hash = 1;", "oneof id { string hash = 1; }"),
        (1, "map<string, string> labels", "map<string, bytes> labels"),
        (1, "(heph.ref) = \"run\"", "(heph.ref) = \"heph\""),
        (1, "COLOUR_RED = 1", "COLOUR_RED = 2"),
        (1, "  option (heph.unset) = true;\n", ""),
        (
            1,
            "  option (heph.cancel) = true;\n  Why why = 1;\n}",
            "  Why why = 1;\n}\nmessage Halt {\n  option (heph.cancel) = true;\n  Stop stop = 1;\n}",
        ),
        (1, "bytes path = 1;", "string path = 1;"),
        (1, "{ id: 5 kind: START }", "{ id: 5 kind: CALL }"),
        (1, "rpc Stdout(heph.Raw)", "rpc Stdout(CreateRequest)"),
        (
            1,
            "absent { drop {} } effect: \"its",
            "absent { refuse {} } effect: \"its",
        ),
        (2, "\\\"done\\\": true", "\\\"done\\\": false"),
        (2, " scope: COMPONENT", ""),
        (3, "since: 3 side: HEPH", "since: 3 side: PLUGIN"),
        (5, "uint32 rows = 1;", "uint32 rows = 1; uint32 cols = 2;"),
        (6, "string text = 1;", "string text = 1 [(heph.until) = 6];"),
        (7, "link: true ", ""),
    ];
    for (from, old, new) in changes {
        let after = ledger_of(&with(TOY, &[(old, new)]));
        for (a, b) in before.0.iter().zip(&after.0) {
            assert_eq!(
                a.digest == b.digest,
                a.number < *from,
                "`{old}` → `{new}` at {}",
                a.number
            );
        }
    }
}

/// A file is read by the message that its field names, so the digest has that name: here both
/// messages stay as they are, and each file changes from one to the other.
#[test]
fn digest_covers_the_format_of_a_records_file() {
    let field = "string entries_file = 2 [(heph.records) = \"Entry\"];\n}\n";
    let files = |one: &str, two: &str| {
        let two_files = format!(
            "string entries_file = 2 [(heph.records) = \"{one}\"];
             string lines_file = 3 [(heph.records) = \"{two}\"];
             }}
             message Line {{ option (heph.file) = true; string text = 1; }}\n"
        );
        ledger_of(&with(TOY, &[(field, &two_files)]))
    };
    let (before, after) = (files("Entry", "Line"), files("Line", "Entry"));
    for (a, b) in before.0.iter().zip(&after.0) {
        assert_ne!(a.digest, b.digest, "number {}", a.number);
    }
}

#[test]
fn digest_does_not_cover_what_does_not_cross() {
    let changes = [
        ("effect: \"notes are not shown\"", "effect: \"other words\""),
        (
            "old_meaning: \"no note was shown\"",
            "old_meaning: \"other words\"",
        ),
        ("  option (heph.view) = true;\n", ""),
    ];
    assert_eq!(ledger_of(&with(TOY, &changes)), ledger_of(TOY));
}

/// An element with neither a feature nor `since`, and one that joins a merged feature, both read
/// as part of a merged number, whose digest then differs.
#[test]
fn refuses_what_changes_a_merged_number() {
    let ledger = ledger_of(TOY);
    for (added, number) in [
        ("uint32 cols = 9;", 1),
        ("uint32 cols = 9 [(heph.feature) = \"target.timeout\"];", 3),
    ] {
        let toy = read(&with(
            TOY,
            &[("string hash = 1;", &format!("string hash = 1;\n  {added}"))],
        ))
        .expect("toy");
        let err = check::merged(&toy, &converters(), &ledger, &[]).expect_err("merged was changed");
        assert!(
            err.to_string().starts_with(&format!("number {number}: ")),
            "{err}"
        );
    }
}

#[test]
fn exception_pins_the_recomputed_digest() {
    let toy = read(TOY).expect("the toy protocol");
    let mut ledger = ledger_of(TOY);
    let right = ledger.0.first().expect("number 1").digest;
    // Number 1 went out with a wrong digest; everything after builds on what was published.
    ledger.0.truncate(1);
    ledger.0.first_mut().expect("number 1").digest = [7; 8];
    let recorded = |digest: [u8; 8]| {
        let line = format!("1 recomputed={} a bug in the tool\n", digest::hex(&digest));
        Exception::parse_all(&line, &ledger).expect("an exception")
    };
    check::merged(&toy, &converters(), &ledger, &[]).expect_err("the line is wrong");
    check::merged(&toy, &converters(), &ledger, &recorded(right)).expect("the exception says so");
    check::merged(&toy, &converters(), &ledger, &recorded([8; 8])).expect_err("a second edit");
}

#[test]
fn ledger_refuses_malformed_lines() {
    let good = "1 00112233445566ff the first\n2 0011223344556677 the second\n";
    let ledger = Ledger::parse(good).expect("good");
    assert_eq!(ledger.newest(), 2);
    assert_eq!(
        ledger.digests(2, 2),
        Some(vec![0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77])
    );
    assert_eq!((ledger.digests(0, 2), ledger.digests(1, 3)), (None, None));
    assert_eq!(Ledger::parse("").expect("no number yet").newest(), 0);
    for bad in [
        "1 00112233445566ff the first",                 // no line feed
        "1 00112233445566ff the first\r\n",             // CR LF
        "1 00112233445566ff the first \n",              // a trailing space
        "1 00112233445566ff the\tfirst\n",              // a tab
        "1  00112233445566ff the first\n",              // two spaces
        "\n",                                           // an empty line
        "01 00112233445566ff the first\n",              // a leading zero
        "0 00112233445566ff the first\n",               // zero
        "+1 00112233445566ff the first\n",              // a sign
        "4294967296 00112233445566ff the first\n",      // too large
        "2 00112233445566ff the first\n",               // does not start at 1
        "1 00112233445566ff a\n1 00112233445566ff a\n", // twice
        "1 00112233445566ff a\n3 00112233445566ff b\n", // skipped
        "1 00112233445566f the first\n",                // odd
        "1 00112233445566FF the first\n",               // upper case
        "1 00112233445566ff\n",                         // no title
    ] {
        assert!(Ledger::parse(bad).is_err(), "{bad:?} was accepted");
    }
}

#[test]
fn exceptions_refuse_malformed_lines() {
    let ledger = Ledger::parse("1 00112233445566ff the first\n").expect("a ledger");
    let parse = |text: &str| Exception::parse_all(text, &ledger);
    assert_eq!(
        parse("1 recomputed=00112233445566ff why\n1 break what, decided\n")
            .expect("good")
            .len(),
        2
    );
    for bad in [
        "2 break what\n",                      // a number that is not there
        "1 recomputed=00112233445566ff\n",     // no reason
        "1 recomputed= why\n",                 // an empty digest
        "1 recomputed=00112233445566FF why\n", // upper case
        "1 broken what\n",                     // no such kind
        "1 break what\n1 break again\n",       // twice
        "01 break what\n",                     // a leading zero
        "1 break what",                        // no line feed
    ] {
        assert!(parse(bad).is_err(), "{bad:?} was accepted");
    }
}
