//! What a vectors file may hold, and that there is one way to write it.

use super::agreement::{Agreement, Answer};
use super::*;
use std::fmt::Debug;

/// This has each kind of record, each end, and an empty message at each place.
const CONVERTER: &str = "\
heph-vectors 1

up TargetDef
in 0a04
out 0a046b

down Outer.Inner_2
in -
out -

down _T
in 6a02
refuse unrepresentable

outbound 12
in 00ff
out 0a

inbound 4294967295
in -
call 3 0a02
got -
call 1 -
got ff
out -

outbound 1
in 01
call 3 0a02
got 0b
refuse malformed
";

const AGREEMENT: &str = "\
heph-vectors 1

feature 1 plugin driver
feature 1 heph assets
feature 4294967295 plugin driver.merge
feature 2 heph big
feature 2 plugin layout

host 0801
plugin -
ok 3 f2f1ba4eaa674d22643563c519a1033c

host -
plugin 0801
refuse 1

host 01
plugin 02
refuse 2

host 01
plugin 02
refuse 4
";

fn file(record: &str) -> String {
    format!("{HEADER}\n\n{record}")
}

/// A file of a table and `record`.
fn agreement(record: &str) -> String {
    file(&format!("feature 1 heph a\n\n{record}"))
}

fn message(bytes: &[u8]) -> Vec<u8> {
    bytes.to_vec()
}

#[test]
fn a_converters_file_is_read_whole() {
    let file = File::read(CONVERTER.as_bytes()).expect("read");
    assert_eq!(file.records.len(), 6);
    let up = Record {
        function: Function::Up("TargetDef".into()),
        input: message(&[0x0a, 4]),
        end: End::Out(message(&[0x0a, 4, 0x6b])),
    };
    assert_eq!(file.records[0], up);
    let call = |op, request: &[u8], reply: &[u8]| Call {
        op,
        request: message(request),
        reply: message(reply),
    };
    let inbound = Record {
        function: Function::Inbound {
            op: u32::MAX,
            calls: vec![call(3, &[0x0a, 2], &[]), call(1, &[], &[0xff])],
        },
        input: vec![],
        end: End::Out(vec![]),
    };
    assert_eq!(file.records[4], inbound);
    assert_eq!(file.records[2].end, End::Refuse(Refuse::Unrepresentable));
    assert_eq!(file.records[5].end, End::Refuse(Refuse::Malformed));
}

#[test]
fn an_agreements_file_is_read_whole() {
    let file = Agreement::read(AGREEMENT.as_bytes()).expect("read");
    let names: Vec<&str> = file.features.iter().map(|f| f.name.as_str()).collect();
    // The order has no meaning, but reading keeps it.
    let listed = ["driver", "assets", "driver.merge", "big", "layout"];
    assert_eq!(names, listed);
    let answers: Vec<Answer> = file.records.iter().map(|r| r.answer).collect();
    let Answer::Ok { number: 3, agreed } = answers[0] else {
        panic!("{:?}", answers[0]);
    };
    assert_eq!(agreed[..2], [0xf2, 0xf1]);
    let refused = [1, 2, 4].map(|rule| Answer::Refuse { rule });
    assert_eq!(answers[1..], refused);
    assert_eq!(file.records[0].host, [8, 1]);
    assert!(file.records[0].plugin.is_empty());
}

#[test]
fn writing_what_was_read_gives_the_same_bytes() {
    let file = File::read(CONVERTER.as_bytes()).expect("read");
    assert_eq!(file.write().expect("write"), CONVERTER);
    let file = Agreement::read(AGREEMENT.as_bytes()).expect("read");
    assert_eq!(file.write().expect("write"), AGREEMENT);
}

/// A file that differs from a good one in one byte is either refused, or is
/// another good file that is written as it was read.
#[test]
fn there_is_one_way_to_write_a_file() {
    fn check(good: &str, rewrite: impl Fn(&[u8]) -> Option<String>) {
        let mut accepted = 0;
        let good = good.as_bytes();
        for at in 0..good.len() {
            let (before, rest) = good.split_at(at);
            let (old, after) = rest.split_first().expect("a byte");
            let mut others = vec![
                [before, after].concat(),
                [before, &[*old, *old], after].concat(),
            ];
            for new in *b"\n\r\t -+01aAfFgx.\0\xff" {
                others.push([before, &[new], after].concat());
                others.push([before, &[new, *old], after].concat());
            }
            for other in others {
                if let Some(written) = rewrite(&other) {
                    let other = String::from_utf8_lossy(&other);
                    assert_eq!(written, other);
                    accepted += 1;
                }
            }
        }
        // Another digit is another message, so not all of them are refused.
        assert!(accepted > 100, "{accepted}");
    }
    check(CONVERTER, |bytes| {
        let file = File::read(bytes).ok()?;
        Some(file.write().expect("write"))
    });
    check(AGREEMENT, |bytes| {
        let file = Agreement::read(bytes).ok()?;
        Some(file.write().expect("write"))
    });
}

/// The examples of a converter may repeat an input, and a repeated record does
/// no harm.
#[test]
fn a_record_may_be_there_twice() {
    let twice = file("up A\nin 01\nout 02\n\nup A\nin 01\nout 02\n");
    let read = File::read(twice.as_bytes()).expect("read");
    assert_eq!(read.records[0], read.records[1]);
    assert_eq!(read.write().expect("write"), twice);
}

/// Why `read` refuses `text`. Panics unless it refuses at `line`.
fn refused<T: Debug>(
    read: impl Fn(&[u8]) -> Result<T, Error>,
    text: impl AsRef<[u8]>,
    line: usize,
) -> Problem {
    let text = text.as_ref();
    let shown = String::from_utf8_lossy(text);
    let error = read(text).expect_err(&shown);
    assert_eq!(error.line, line, "{shown:?}: {error}");
    error.problem
}

/// Checks the line rules that both kinds of file share, on one file of each.
#[test]
fn a_file_of_other_lines_is_refused() {
    fn check<T: Debug>(read: impl Fn(&[u8]) -> Result<T, Error> + Copy, good: &str) {
        read(good.as_bytes()).expect("good");
        let lines = good.lines().count();
        let at = |text: &str, line| refused(read, text, line);

        assert_eq!(at("", 1), Problem::Header);
        assert_eq!(at("\n", 1), Problem::Header);
        assert_eq!(at("heph-vectors 1\n", 2), Problem::NoRecords);
        assert_eq!(at("heph-vectors 1", 1), Problem::NoLineFeed);
        let nothing = matches!(at("heph-vectors 1\n\n", 3), Problem::Ends { .. });
        assert!(nothing);
        for header in [
            "heph-vectors 2",
            "heph-vectors 01",
            "heph-vectors",
            "heph-vectors  1",
            " heph-vectors 1",
            "Heph-Vectors 1",
            "heph-vectors 1 1",
        ] {
            let text = good.replacen(HEADER, header, 1);
            assert_eq!(at(&text, 1), Problem::Header, "{header:?}");
        }
        let text = good.replacen("\n\n", "\n", 1);
        assert!(matches!(at(&text, 2), Problem::Unexpected { .. }));

        // The end.
        let cut = good.strip_suffix('\n').expect("a line feed");
        assert_eq!(at(cut, lines), Problem::NoLineFeed);
        let more = format!("{good}\n");
        assert!(matches!(at(&more, lines + 2), Problem::Ends { .. }));
        let more = format!("{good}\n\n");
        assert!(matches!(at(&more, lines + 2), Problem::Unexpected { .. }));

        // Two empty lines, after the header and between two blocks.
        let text = good.replacen("\n\n", "\n\n\n", 1);
        assert!(matches!(at(&text, 3), Problem::Unexpected { .. }));
        let (first, last) = good.rsplit_once("\n\n").expect("two blocks");
        let text = format!("{first}\n\n\n{last}");
        let line = first.lines().count() + 2;
        assert!(matches!(at(&text, line), Problem::Unexpected { .. }));

        // Changes in every line, the empty ones too.
        for line in 1..=lines {
            let with = |change: &dyn Fn(&str) -> Vec<u8>| {
                let mut text = Vec::new();
                for (index, old) in good.lines().enumerate() {
                    if index + 1 == line {
                        text.extend(change(old));
                    } else {
                        text.extend(old.as_bytes());
                    }
                    text.push(b'\n');
                }
                refused(read, text, line)
            };
            for (tail, problem) in [
                (&b"\r"[..], Problem::Character),
                (b"\t", Problem::Character),
                (b" ", Problem::TrailingSpace),
                (b"\0", Problem::Character),
                (b"\x7f", Problem::Character),
                (b"\xff", Problem::Character),
                ("é".as_bytes(), Problem::Character),
                ("\u{2028}".as_bytes(), Problem::Character),
            ] {
                let after = with(&|old| [old.as_bytes(), tail].concat());
                assert_eq!(after, problem, "line {line}: {tail:?}");
            }
            let mark = "\u{feff}".as_bytes();
            let before = with(&|old| [mark, old.as_bytes()].concat());
            assert_eq!(before, Problem::Character);
            with(&|old| format!(" {old}").into_bytes());
            with(&|old| format!("{old} x").into_bytes());
        }
    }
    check(File::read, CONVERTER);
    check(Agreement::read, AGREEMENT);
}

#[test]
fn a_record_of_other_lines_is_refused() {
    // The line of the record at which it is refused, counted from 1.
    let cases = [
        // Without an end, with both, with two, with something after it.
        ("up A\nin 01\n", 3),
        ("up A\nin 01\nout 02\nrefuse malformed\n", 4),
        ("up A\nin 01\nrefuse malformed\nout 02\n", 4),
        ("up A\nin 01\nout 02\nout 02\n", 4),
        ("up A\nin 01\nrefuse malformed\nrefuse malformed\n", 4),
        ("up A\nin 01\nout 02\nup B\n", 4),
        ("outbound 1\nin 01\nout 02\ncall 1 -\ngot -\n", 4),
        // Without its other lines, or with one twice.
        ("up A\n", 2),
        ("up A\nout 02\n", 2),
        ("up A\nin 01\nin 01\nout 02\n", 3),
        ("in 01\nout 02\n", 1),
        ("up A\nup A\nin 01\nout 02\n", 2),
        // A `call` and its `got` go together, and belong to an op.
        ("outbound 1\nin 01\ncall 3 02\n", 4),
        ("outbound 1\nin 01\ncall 3 02\nout 02\n", 4),
        ("outbound 1\nin 01\ncall 3 02\ncall 3 02\ngot 01\n", 4),
        ("outbound 1\nin 01\ngot 02\nout 02\n", 3),
        ("outbound 1\nin 01\ncall 3 02\ngot 02\n", 5),
        ("outbound 1\ncall 3 02\ngot 02\nin 01\nout 02\n", 2),
        ("up A\nin 01\ncall 3 02\ngot 02\nout 02\n", 3),
        ("down A\nin 01\ncall 3 02\ngot 02\nout 02\n", 3),
        ("inbound 1\nin 01\ncall 3\ngot 02\nout 02\n", 3),
        ("inbound 1\nin 01\ncall 02\ngot 02\nout 02\n", 3),
        // Words.
        ("Up A\nin 01\nout 02\n", 1),
        ("sideways A\nin 01\nout 02\n", 1),
        ("host 01\nplugin 02\nrefuse 1\n", 1),
        ("up  A\nin 01\nout 02\n", 1),
        ("up A B\nin 01\nout 02\n", 1),
        ("up A\nin 01 02\nout 02\n", 2),
        ("up A\nin 01\nout\n", 3),
        ("up A\nin 01\nrefuse\n", 3),
        ("up A\nin 01\nrefuse Malformed\n", 3),
        ("up A\nin 01\nrefuse other\n", 3),
        ("up A\nin 01\nrefuse 1\n", 3),
        ("up A\nin 01\nrefuse malformed 02\n", 3),
        ("up A\nin 01\n# a remark\nout 02\n", 3),
    ];
    for (record, line) in cases {
        let problem = refused(File::read, file(record), line + 2);
        let named = matches!(problem, Problem::Unexpected { .. } | Problem::Ends { .. });
        assert!(named, "{record:?}: {problem:?}");
    }
}

#[test]
fn a_message_is_written_one_way() {
    for bad in [
        "", "0", "001", "0A", "aB", "0x01", "--", "-01", "01-", "zz", "+1",
    ] {
        for (record, line) in [
            (format!("up A\nin {bad}\nout 02\n"), 2),
            (format!("up A\nin 01\nout {bad}\n"), 3),
            (
                format!("outbound 1\nin 01\ncall 3 {bad}\ngot 02\nout 02\n"),
                3,
            ),
            (
                format!("outbound 1\nin 01\ncall 3 02\ngot {bad}\nout 02\n"),
                4,
            ),
        ] {
            refused(File::read, file(&record), line + 2);
        }
        for (record, line) in [
            (format!("host {bad}\nplugin 02\nrefuse 1\n"), 1),
            (format!("host 01\nplugin {bad}\nrefuse 1\n"), 2),
        ] {
            refused(Agreement::read, agreement(&record), line + 4);
        }
    }
}

#[test]
fn a_number_is_written_one_way() {
    let sum = "f2f1ba4eaa674d22643563c519a1033c";
    for bad in [
        "",
        "0",
        "01",
        "00",
        "+1",
        "-1",
        "1.0",
        "0x1",
        "1_0",
        "4294967296",
        "99999999999999999999",
        "one",
    ] {
        for (record, line) in [
            (format!("outbound {bad}\nin 01\nout 02\n"), 1),
            (format!("inbound {bad}\nin 01\nout 02\n"), 1),
            (
                format!("inbound 1\nin 01\ncall {bad} 02\ngot 02\nout 02\n"),
                3,
            ),
        ] {
            refused(File::read, file(&record), line + 2);
        }
        let record = format!("host 01\nplugin 02\nok {bad} {sum}\n");
        refused(Agreement::read, agreement(&record), 7);
        let table = format!("feature {bad} heph a\n\nhost 01\nplugin 02\nrefuse 1\n");
        refused(Agreement::read, file(&table), 3);
    }
}

#[test]
fn a_name_of_a_message_is_an_identifier() {
    for good in ["A", "a", "_", "A1", "A.B.c_2", "A._1"] {
        let text = file(&format!("up {good}\nin 01\nout 02\n"));
        File::read(text.as_bytes()).expect(good);
    }
    for bad in [
        "", ".", "A.", ".A", "A..B", "1A", "A.1", "A-B", "A/B", "A:B", "$",
    ] {
        for head in ["up", "down"] {
            let text = file(&format!("{head} {bad}\nin 01\nout 02\n"));
            refused(File::read, text, 3);
        }
    }
}

#[test]
fn an_agreement_of_other_lines_is_refused() {
    let sum = "f2f1ba4eaa674d22643563c519a1033c";
    let cases = [
        ("host 01\nplugin 02\n", 3),
        ("host 01\nrefuse 1\n", 2),
        ("plugin 02\nhost 01\nrefuse 1\n", 1),
        ("heph 01\nplugin 02\nrefuse 1\n", 1),
        ("host 01\nplugin 02\nrefuse 1\nrefuse 1\n", 4),
        ("host 01\nplugin 02\nrefuse 0\n", 3),
        // This rule only turns features off.
        ("host 01\nplugin 02\nrefuse 3\n", 3),
        ("host 01\nplugin 02\nrefuse 5\n", 3),
        ("host 01\nplugin 02\nrefuse 01\n", 3),
        ("host 01\nplugin 02\nrefuse malformed\n", 3),
        ("host 01\nplugin 02\nok 1\n", 3),
        ("host 01\nplugin 02\nok 1 -\n", 3),
        ("host 01\nplugin 02\nok 1 f2f1\n", 3),
        ("up A\nin 01\nout 02\n", 1),
        // A second table.
        ("feature 1 heph b\n", 1),
    ];
    for (record, line) in cases {
        refused(Agreement::read, agreement(record), line + 4);
    }
    let upper = sum.to_uppercase();
    let short = "f2f1ba4eaa674d22643563c519a103";
    for bad in [&upper, short, &format!("{sum}00")] {
        let record = format!("host 01\nplugin 02\nok 1 {bad}\n");
        refused(Agreement::read, agreement(&record), 7);
    }
}

#[test]
fn a_table_of_other_lines_is_refused() {
    let record = "\nhost 01\nplugin 02\nrefuse 1\n";
    let longest = "a".repeat(64);
    let long = "a".repeat(65);
    for good in [
        "feature 1 heph a",
        "feature 1 plugin a.b_2",
        &format!("feature 1 plugin {longest}"),
    ] {
        let text = file(&format!("{good}\n{record}"));
        Agreement::read(text.as_bytes()).expect(good);
    }
    for bad in [
        "feature 1 host a",
        "feature 1 a",
        "feature 1 heph",
        "feature heph a",
        "feature heph 1 a",
        "feature 1 heph a b",
        "feature 1 heph a link drop",
        "feature 1 heph A",
        "feature 1 heph a.",
        "Feature 1 heph a",
        &format!("feature 1 heph {long}"),
    ] {
        refused(Agreement::read, file(&format!("{bad}\n{record}")), 3);
    }
    // A name belongs to one feature of one side.
    let twice = "feature 1 heph a\nfeature 2 plugin a\n";
    let problem = refused(Agreement::read, file(&format!("{twice}{record}")), 4);
    assert_eq!(problem, Problem::DoubleName { name: "a".into() });
    // A file without a table, and a file with only a table.
    refused(Agreement::read, file(record.trim_start()), 3);
    let table = file("feature 1 heph a\n");
    let only = refused(Agreement::read, table, 4);
    assert_eq!(only, Problem::NoRecords);
}

/// The writer fails on a value that no file can hold. Otherwise a file that
/// cannot be read could be frozen.
#[test]
fn what_cannot_be_read_back_is_not_written() {
    let record = |function| Record {
        function,
        input: vec![],
        end: End::Out(vec![]),
    };
    let calls = |op| {
        let (request, reply) = (vec![], vec![]);
        vec![Call { op, request, reply }]
    };
    let good = Function::Up("A".into());
    let records = vec![record(good)];
    File { records }.write().expect("write");
    File { records: vec![] }.write().expect_err("no records");
    for bad in [
        Function::Up(String::new()),
        Function::Down("A\nin -".into()),
        Function::Up("A\nin -\nout -\n\nup B".into()),
        Function::Outbound {
            op: 0,
            calls: vec![],
        },
        Function::Inbound {
            op: 1,
            calls: calls(0),
        },
    ] {
        let file = File {
            records: vec![record(bad)],
        };
        file.write().expect_err("not written");
    }

    let good = Agreement::read(AGREEMENT.as_bytes()).expect("read");
    let with = |change: &dyn Fn(&mut Agreement)| {
        let mut bad = good.clone();
        change(&mut bad);
        bad.write().expect_err("not written");
    };
    with(&|a| a.records.clear());
    with(&|a| a.features.clear());
    with(&|a| a.features[0].added = 0);
    with(&|a| a.features[0].name = "assets".into());
    with(&|a| a.records[0].answer = Answer::Refuse { rule: 3 });
}

/// An error shows a line of the file, and cannot drive the terminal or flood
/// it.
#[test]
fn an_error_names_the_line_and_shows_little_of_it() {
    let text = file(&format!("up A\nin {}x\nout 02\n", "ab".repeat(1000)));
    let error = File::read(text.as_bytes()).expect_err("refused");
    let shown = format!("in {}…", "ab".repeat(38) + "a");
    let expected = format!("line 4: expected `in` and a message in hex, not \"{shown}\"");
    assert_eq!(error.to_string(), expected);
}
