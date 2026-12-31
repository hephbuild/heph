//! What a pattern means, wherever heph reads one from a plugin or a BUILD file.
//! The table of globs is in `pattern_table`.

use crate::pattern_table::{GLOBS, NO_GLOBS};
use hattach::{AttachDecl, AttachEntry, AttachGlob, AttachPattern, EntryGlobs, Scanner};
use hcore::hartifactcontent::PathFilter;
use std::path::Path;

/// `fs.skip`, the filters of a dependency and the `files` of an `attach` read
/// the same pattern language, and the meaning of a pattern never changes.
#[test]
fn patterns_keep_their_meaning() {
    let mut wrong = Vec::new();
    let mut check = |reader: &str, pattern: &str, path: &str, is: bool, want: bool| {
        if is != want {
            wrong.push(format!("{reader}: {pattern:?} on {path:?} is {is}"));
        }
    };
    for (pattern, hits, misses) in GLOBS {
        let owned = [(*pattern).to_owned()];
        let skip = hwalk::Ignore::new(&[], &owned).expect(pattern);
        skip.ensure_compiled().expect(pattern);
        // A filter without one of these characters is a literal path (`FILTERS`).
        let filter = pattern
            .contains(['*', '?', '[', ']', '{', '}', '<', '>', '\\', ','])
            .then(|| PathFilter::new(&owned));
        // An `attach` does not accept `\`.
        let attach = (!pattern.contains('\\')).then(|| {
            let entry = AttachEntry::new(&AttachDecl::file(*pattern)).expect(pattern);
            let one = AttachGlob::new(pattern).expect(pattern);
            (EntryGlobs::new(&entry).expect(pattern), one)
        });
        let paths = hits.iter().map(|p| (p, true));
        for (path, want) in paths.chain(misses.iter().map(|p| (p, false))) {
            let rel = Path::new(path);
            check("fs.skip", pattern, path, skip.exclude_file(rel), want);
            if let Some(filter) = &filter {
                check("a filter", pattern, path, filter.matches(rel), want);
            }
            if let Some((entry, one)) = &attach {
                check("an attach", pattern, path, entry.matches(rel), want);
                let one = one.matches(rel).expect(pattern);
                check("an attach's path", pattern, path, one, want);
            }
        }
    }
    for pattern in NO_GLOBS {
        let owned = [(*pattern).to_owned()];
        let refused = hwalk::Ignore::new(&[], &owned).is_err() && AttachGlob::new(pattern).is_err();
        assert!(
            refused,
            "{pattern:?} is accepted now: give it a row in GLOBS"
        );
        // A filter never fails to parse: a bad pattern is a literal path.
        let filter = PathFilter::new(&owned);
        check(
            "a filter",
            pattern,
            pattern,
            filter.matches(Path::new(pattern)),
            true,
        );
    }
    for (pattern, hits, misses) in FILTERS {
        let filter = PathFilter::new(&[(*pattern).to_owned()]);
        let paths = hits.iter().map(|p| (p, true));
        for (path, want) in paths.chain(misses.iter().map(|p| (p, false))) {
            check(
                "a filter",
                pattern,
                path,
                filter.matches(Path::new(path)),
                want,
            );
        }
    }
    assert!(wrong.is_empty(), "{:#?}", wrong);
}

/// A filter is a literal path unless it has one of `*?[]{}<>\,`, so these rows
/// differ from [`GLOBS`].
#[rustfmt::skip]
const FILTERS: &[crate::pattern_table::Row] = &[
    ("$.go", &["$.go"], &["a.go"]),
    ("a:b", &["a:b"], &["a"]),
    ("a(b)", &["a(b)"], &["ab"]),
];

/// Lines, each with the symbol found in it.
type Symbols = &'static [(&'static str, &'static str)];

/// The promise of [`GLOBS`], for the `pattern` of an `attach`: a regular
/// expression, lines with the symbol that its first match gives, and lines
/// without a match. A row is never changed or removed. A character that Unicode
/// adds may join a class that covers every script (`\w`, `\p{L}`). A character
/// that is already in a class stays in it.
///
/// If an upgrade of `regex` makes this fail, do not merge the upgrade as it is.
#[rustfmt::skip]
const REGEXES: &[(&str, Symbols, &[&str])] = &[
    // Characters that match themselves.
    ("main", &[("func main", "main")], &["Main", "mai n"]),
    ("é愛", &[("xé愛", "é愛")], &["e\u{301}愛"]),
    ("a]b}c-d,e&f~g#h i/j<k>:=!@%_'\"`;", &[("a]b}c-d,e&f~g#h i/j<k>:=!@%_'\"`;", "a]b}c-d,e&f~g#h i/j<k>:=!@%_'\"`;")], &["ab"]),
    ("", &[("", ""), ("a", "")], &[]),
    // `\` before a special character, and before other punctuation.
    (r"\\\.\+\*\?\(\)\|\[\]\{\}\^\$", &[(r"\.+*?()|[]{}^$", r"\.+*?()|[]{}^$")], &["a"]),
    (r##"\#\&\-\~\/\"\'\!\%\,\:\;\=\@\_\`\ "##, &[(r##"#&-~/"'!%,:;=@_` "##, r##"#&-~/"'!%,:;=@_` "##)], &["a"]),
    (r"a\tb", &[("a\tb", "a\tb")], &["a b", "atb"]),
    (r"\f\v\a", &[("\u{c}\u{b}\u{7}", "\u{c}\u{b}\u{7}")], &["fva"]),
    (r"a\n", &[], &["a", "an"]),
    (r"\x41\x{e9}\u00e9\u{e9}\U000000e9", &[("Aéééé", "Aéééé")], &["x41"]),
    // `.`: one character.
    ("a.c", &[("abc", "abc"), ("aéc", "aéc"), ("a\tc", "a\tc")], &["ac", "abbc"]),
    // Classes.
    ("[abc]+", &[("xcabx", "cab")], &["x", "B"]),
    ("[a-cX-Z_]+", &[("daYb_-", "aYb_")], &["d-"]),
    ("[à-ï]", &[("é", "é")], &["e", "ñ"]),
    ("[^a-c]+", &[("abxyc", "xy"), ("é", "é")], &["abc"]),
    ("[a^]+", &[("^a", "^a")], &["b"]),
    ("[]a]+", &[("b]a", "]a")], &["b["]),
    ("[^]a]+", &[("]ab[", "b[")], &["]a"]),
    ("[-a]+[a-]", &[("b-a", "-a")], &["b"]),
    (r"[\\\[\]\^\-\&\~]+", &[(r"a\[]^-&~", r"\[]^-&~")], &["a"]),
    ("[.*+?(){}|$]+", &[("a.*+?(){}|$", ".*+?(){}|$")], &["a"]),
    (r"[\w.]+", &[("-a.é_1", "a.é_1")], &["-"]),
    (r"[^\s\d]+", &[(" 1ab2", "ab")], &["1 2"]),
    ("[a[0-9]]+", &[("ba1", "a1")], &["b"]),
    ("[a-z&&[^aeiou]]+", &[("aebc", "bc")], &["aei"]),
    ("[a-z--[aeiou]]+", &[("aebc", "bc")], &["aei"]),
    ("[a-c~~b-d]+", &[("bad", "ad")], &["bc"]),
    ("[[:alpha:]]+[[:digit:][:^ascii:]]", &[("ab1", "ab1"), ("abé", "abé")], &["1", "ab"]),
    ("[[:word:]]+[[:punct:]][[:space:]][[:upper:]][[:lower:]][[:xdigit:]][[:alnum:]][[:blank:]]", &[("a_! Abfz ", "a_! Abfz ")], &["a"]),
    // An unknown class name is read as a class inside a class.
    ("[[:bogus:]]", &[("xb", "b"), (":", ":")], &["x"]),
    ("[[.a.]][[=a=]]", &[(".=", ".="), ("aa", "aa")], &["=."]),
    // Classes that cover every script.
    (r"\d+", &[("a12", "12"), ("٣", "٣")], &["a", "½"]),
    (r"\w+", &[("-aé_1愛-", "aé_1愛"), ("e\u{301}", "e\u{301}")], &["-", " "]),
    (r"a\sb", &[("a b", "a b"), ("a\tb", "a\tb"), ("a\u{a0}b", "a\u{a0}b")], &["ab", "a_b"]),
    (r"\D\W\S", &[("a-b", "a-b")], &["1-b", "aéb", "a- "]),
    (r"\p{L}+\pN", &[("aé愛1", "aé愛1")], &["1a", "_1"]),
    (r"\P{L}\PN", &[("1a", "1a")], &["aa", "11"]),
    (r"\p{Greek}+\p{Script=Cyrillic}\p{sc=Latin}", &[("xλжa", "λжa")], &["aaa"]),
    (r"\p{Lu}\p{Lowercase}\p{gc:Nd}\p{gc!=L}", &[("Ab1-", "Ab1-")], &["ab1-", "Ab1a"]),
    (r"\p{Uppercase_Letter}\p{Alphabetic}\p{White_Space}", &[("Aé ", "Aé ")], &["aé "]),
    // Anchors and word boundaries.
    ("^ab", &[("abab", "ab")], &["xab", " ab"]),
    ("ab$", &[("abab", "ab")], &["abx", "ab "]),
    (r"\Aab\z", &[("ab", "ab")], &["abx", "xab"]),
    (r"\bfn\b", &[("a fn(", "fn")], &["afn", "fna", "fné"]),
    (r"a\Bb", &[("ab", "ab")], &["a b"]),
    (r"\b{start}a+\b{end}", &[("b aa-", "aa")], &["ba", "ab"]),
    (r"\<a+\>", &[("b aa-", "aa")], &["ba", "ab"]),
    (r"\b{start-half}a+\b{end-half}", &[("-aa-", "aa")], &["ba", "ab"]),
    // Repetition, greedy and lazy.
    ("ba*", &[("baa", "baa"), ("b", "b")], &["a"]),
    ("ba+", &[("baa", "baa")], &["b"]),
    ("ba?", &[("baa", "ba"), ("b", "b")], &["a"]),
    ("ba{2}", &[("baaa", "baa")], &["ba"]),
    ("ba{2,}", &[("baaa", "baaa")], &["ba"]),
    ("ba{1,2}", &[("baaa", "baa")], &["b"]),
    ("b{0}a", &[("ba", "a")], &["b"]),
    ("ba*?", &[("baa", "b")], &["a"]),
    ("ba+?", &[("baa", "ba")], &["b"]),
    ("ba??", &[("baa", "b")], &["a"]),
    ("ba{2}?a{1,2}?a{1,}?", &[("baaaaaa", "baaaa")], &["baaa"]),
    ("a**", &[("aa", "aa")], &[]),
    ("[a-z]{1000}", &[], &["a"]),
    // The first alternative that matches wins, not the longest.
    ("a|ab", &[("ab", "a")], &["b"]),
    ("(?:a|b)c", &[("abc", "bc")], &["ab"]),
    ("x(?:a||b)", &[("xb", "x"), ("xa", "xa")], &["a"]),
    // The group gives its last repetition, or nothing when it did not take part.
    (r"^func (Test\w*)\(", &[("func TestA(t", "TestA")], &["func Test A(", " func TestA("]),
    ("(?P<name>a+)b", &[("caab", "aa")], &["b"]),
    ("(?<name>a+)b", &[("caab", "aa")], &["b"]),
    ("(?:([ab]),?)+", &[("a,b", "b")], &["c"]),
    ("(a)|b", &[("b", ""), ("a", "a")], &["c"]),
    ("a()b", &[("ab", "")], &["a"]),
    // Flags.
    ("(?i)aé", &[("AÉ", "AÉ")], &["ae"]),
    ("(?i)k[s]", &[("\u{212a}\u{17f}", "\u{212a}\u{17f}")], &["k"]),
    ("(?i)ß", &[("\u{1e9e}", "\u{1e9e}")], &["ss"]),
    ("a(?i)b(?-i)c", &[("aBc", "aBc")], &["ABc", "aBC"]),
    ("(?i:a)b", &[("Ab", "Ab")], &["AB"]),
    ("(?s)a.b", &[("axb", "axb")], &["ab"]),
    ("(?m)^a$", &[("a", "a")], &["ba"]),
    ("(?mR)^a$", &[("a", "a")], &["ab"]),
    ("(?U)a+", &[("aa", "a")], &["b"]),
    ("(?U)a+?", &[("aa", "aa")], &["b"]),
    ("(?x) a b # c", &[("ab", "ab")], &["a b"]),
    (r"(?x) a\ b [ c ]", &[("a bc", "a bc")], &["abc"]),
    (r"(?-u)\w+", &[("éab", "ab")], &["é"]),
    (r"(?-u:\d)\b", &[("٣ 3", "3")], &["٣"]),
    (r"(?-u)\xff", &[], &["ÿ"]),
];

/// What `pattern` refuses. If heph starts to accept one, move its row to
/// [`REGEXES`].
#[rustfmt::skip]
const NO_REGEXES: &[&str] = &[
    "(?=a)", "(?!a)", "(?<=a)", "(?<!a)", "(?>a)", r"(a)\1", r"\k<a>",
    "(", ")", "(a", "a)", "[", "[a", "[]", "[^]", "[b-a]",
    "*", "+a", "?", "a|*", "{", "a{", "a{x}", "a{2", "a{2,1}", "{2}", "a{}", "a{,}", "a{,2}",
    r"\p{^L}", r"\",r"\q", r"\y", r"\_a\e", r"\0", r"\8", r"\x4", r"\x{110000}", r"\u{d800}", r"\Z", r"\Q", r"\G", r"\K", r"\X", r"\R", r"\h",
    r"\p", r"\p{Bogus}", r"\p{Script=Bogus}", r"\b{bogus}",
    "(?z)a", "(?", "(?i", "(?ii)a", "(?-)a", "(?P=a)", "(?P<1>a)", "(?P<>a)",
    // One group at most.
    "(a)(b)", "(a(b))", "(?P<a>a)(?P<a>b)",
];

#[tokio::test]
async fn regexes_keep_their_meaning() {
    let mut wrong = Vec::new();
    let scanner = Scanner::default();
    for (source, hits, misses) in REGEXES {
        let pattern = match AttachPattern::new(source) {
            Ok(pattern) => pattern,
            Err(e) => {
                wrong.push(format!("{source:?}: {e}"));
                continue;
            }
        };
        let hits = hits.iter().map(|(line, symbol)| (line, Some(*symbol)));
        for (line, want) in hits.chain(misses.iter().map(|line| (line, None))) {
            let bytes = format!("{line}\n").into_bytes().into();
            let scan = scanner.scan(bytes, [&pattern]).await;
            if let Some(failure) = scan.patterns.iter().find_map(|p| p.failure.as_ref()) {
                wrong.push(format!("{source:?}: {failure:?}"));
            }
            let is = scan.matches.first().map(|m| &*m.symbol);
            if is != want {
                wrong.push(format!("{source:?} on {line:?} is {is:?}, not {want:?}"));
            }
        }
    }
    for source in NO_REGEXES {
        if AttachPattern::new(source).is_ok() {
            wrong.push(format!(
                "{source:?} is accepted now: give it a row in REGEXES"
            ));
        }
    }
    assert!(wrong.is_empty(), "{:#?}", wrong);
}
