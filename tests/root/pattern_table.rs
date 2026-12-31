//! What glob patterns mean, for the test `patterns_keep_their_meaning` of each
//! crate that compiles them on its own: `patterns.rs` beside this file, the
//! `archive` crate and `pluginfs`. Output globs are another language, with its
//! own table in `driver-support`.
//!
//! This is a promise to every BUILD file, and to every plugin from number 1 of
//! the plugin protocol on: **what heph accepts as a glob, every later heph
//! accepts, with the same meaning.** So a row is never changed or removed. If
//! an upgrade of `wax` or `regex` turns a row red, the upgrade cannot go in as
//! it is. A new row for a pattern that an upgrade adds is welcome.

/// A pattern, paths that it matches, and paths that it does not.
pub type Row = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

#[rustfmt::skip]
pub const GLOBS: &[Row] = &[
    // What stands for itself, though a regular expression reads it otherwise.
    ("gen/a.go", &["gen/a.go"], &["gen/a_go", "gen/A.go", "a.go", "gen/a.go/b", "gen"]),
    ("a+b|c^d#e~f&g-h!i@j=k%l;m'n\"o p", &["a+b|c^d#e~f&g-h!i@j=k%l;m'n\"o p"], &["aab"]),
    ("..a/.b", &["..a/.b"], &["xxa/.b", "..a/xb"]),
    ("é", &["é"], &["e\u{301}", "É", "e"]),
    // `?`: one character of a name.
    ("?.go", &["a.go", "é.go", "..go", "愛.go"], &[".go", "ab.go", "e\u{301}.go", "/.go"]),
    ("a?b", &["axb"], &["a/b", "ab"]),
    ("???", &["abc"], &["ab", "abcd", "a/b"]),
    // `*`: within one name, a leading dot too.
    ("*", &["a", ".a", "a.b"], &["a/b"]),
    ("*.go", &["a.go", ".go", ".a.go", "a.b.go"], &["d/a.go", "a.gox", "a.GO"]),
    ("a*", &["a", "ab"], &["ba", "a/b"]),
    ("a*b*c", &["abc", "axbxc", "abbcc"], &["ab", "a/b/c"]),
    ("a/*", &["a/b", "a/.b"], &["a", "a/b/c", "ab"]),
    ("*/a", &["b/a"], &["a", "c/b/a"]),
    ("a/*/b", &["a/x/b"], &["a/b", "a/x/y/b"]),
    // `$`: as `*`.
    ("$.go", &["a.go", ".go", "a.b.go"], &["d/a.go", "a.gox"]),
    ("a$", &["a", "ab"], &["a/b", "ba"]),
    // `**`: any number of names, also none, at each place.
    ("**", &["a", "a/b/c", ".a/.b"], &[]),
    ("**/a", &["a", "b/a", "c/b/a"], &["ba", "a/b", "b/ca"]),
    ("**/*.go", &["a.go", "d/e/a.go", ".d/.go"], &["a.gox", "a.go/b"]),
    ("a/**", &["a", "a/b", "a/b/c", "a/.b"], &["ab", "ab/c", "b/a"]),
    ("a/**/b", &["a/b", "a/x/b", "a/x/y/b"], &["ab", "a", "b", "a/xb", "xa/b"]),
    ("a/**/*", &["a/b", "a/b/c"], &["ab", "b/a"]),
    ("**/a/**", &["a", "a/b", "x/a", "x/a/b/c"], &["xa", "xa/b", "ax/b"]),
    ("**/a/**/b", &["a/b", "x/a/y/b"], &["a", "b", "xa/b"]),
    ("**/.git/**", &[".git", ".git/config", "a/.git/x/y"], &[".gitignore", "a/.github/x"]),
    // `[…]`: one of these characters.
    ("[ab].go", &["a.go", "b.go"], &["c.go", "ab.go", ".go", "A.go"]),
    ("[a-c]", &["a", "b", "c"], &["d", "-", "B"]),
    ("[qa-cX-Z]", &["q", "b", "Y"], &["d", "x", "-"]),
    ("[à-ï]", &["é"], &["e", "ñ", "e\u{301}"]),
    ("[*]", &["*"], &["a", ""]),
    ("[?].go", &["?.go"], &["a.go"]),
    ("[$][:][<][>][(][)][{][}][,]", &["$:<>(){},"], &["$:<>(){}"]),
    ("[.]", &["."], &["a"]),
    ("[a!]", &["a", "!"], &["b"]),
    // It does not negate.
    ("[^ab]", &["^", "a", "b"], &["c"]),
    // No class of a regular expression.
    ("[a&&b]", &["a", "&", "b"], &["c"]),
    ("[a~~b]", &["a", "~", "b"], &["c"]),
    (r"[a\-]", &["a", "-"], &["b", "\\"]),
    (r"[+\--a]", &["+", "-", "0", "a"], &["b", "*"]),
    (r"[\[\]]", &["[", "]"], &["\\", "a"]),
    // `/` is in no class, and a range from high to low has nothing in it.
    ("a[/]b", &[], &["a/b", "ab", "a[/]b"]),
    ("a[+-9]b", &["a+b", "a.b", "a5b"], &["a/b"]),
    ("[c-a]", &[], &["a", "b", "c", "-"]),
    // `[!…]`: one that is none of them, and not `/`.
    ("[!ab].go", &["c.go", "é.go", "!.go", "..go"], &["a.go", "b.go", ".go", "cd.go"]),
    ("[!a-c]", &["d", "-"], &["a", "b", "c"]),
    ("a[!b]c", &["axc"], &["abc", "a/c", "ac"]),
    ("[!!]", &["a"], &["!"]),
    // `{…}`: one of the alternatives.
    ("{a,b}", &["a", "b"], &["c", "ab", "a,b", "{a,b}"]),
    ("{a}", &["a"], &["{a}"]),
    ("*.{go,rs}", &["a.go", "a.rs"], &["a.c", "a.go,rs"]),
    ("{a,b/*.go}", &["a", "b/x.go"], &["b", "a/x.go"]),
    ("{a,{b,c}d}e", &["ae", "bde", "cde"], &["be", "ade"]),
    ("a/{b,c}/d", &["a/b/d", "a/c/d"], &["a/d", "a/b/c/d"]),
    ("a/{b,c}", &["a/b", "a/c"], &["a", "a/bc"]),
    ("{a,ab}c", &["ac", "abc"], &["abbc"]),
    ("{a/**,b}", &["a", "a/x/y", "b"], &["b/x"]),
    ("{**/a,b}", &["a", "x/y/a", "b"], &["x/b"]),
    ("**/{.git,.hg}/**", &[".git/x", "a/.hg", "a/.hg/b/c"], &["a/.svn/b"]),
    ("{?,??}.go", &["a.go", "ab.go"], &["abc.go"]),
    ("*{a,b*}", &["xa", "xbx", "a"], &["xc"]),
    // `<…>`: so many times.
    ("<a:1,2>", &["a", "aa"], &["", "aaa", "b"]),
    ("<a:2>", &["aa"], &["a", "aaa"]),
    ("<a:2,>", &["aa", "aaaaa"], &["a"]),
    ("<a:0,1>b", &["b", "ab"], &["aab"]),
    ("x<a:>", &["xa", "xaa"], &["x"]),
    ("x<a>", &["x", "xa", "xaa"], &["xb"]),
    ("<[0-9]:4>.log", &["2026.log"], &["202.log", "20261.log", "a026.log"]),
    ("a/<b/:1,2>c", &["a/b/c", "a/b/b/c"], &["a/c", "a/b/b/b/c"]),
    ("<{a,b}:2>", &["ab", "ba", "aa"], &["a", "abc"]),
    ("<<a:2>b:2>", &["aabaab"], &["aab", "abab"]),
    ("<[!.]*/>[!.]*", &["a", "a/b", "a/b/c"], &[".a", "a/.b", ".a/b"]),
    // `(?i)`: what is behind it, in any case.
    ("(?i)a.go", &["a.go", "A.GO"], &["b.go"]),
    ("a(?i)b", &["ab", "aB"], &["Ab"]),
    ("(?i)a(?-i)b", &["ab", "Ab"], &["aB"]),
    ("(?i)(?-i)a", &["a"], &["A"]),
    ("(?i-i)a", &["a"], &["A"]),
    ("(?-i)a", &["a"], &["A"]),
    ("*.(?i){jpg,png}", &["a.jpg", "A.PNG"], &["a.gif"]),
    // Behind it is also what follows the `}`.
    ("{(?i)a,b}c", &["ac", "Ac", "Bc", "aC"], &["cc"]),
    ("(?i)é", &["é", "É"], &["e"]),
    ("(?i)k", &["k", "K", "\u{212a}"], &["x"]),
    ("(?i)ß", &["ß", "\u{1e9e}"], &["ss", "SS"]),
    // It reaches a class only through a name's text in front of it.
    ("(?i)[a]", &["a"], &["A"]),
    ("(?i)x[a]", &["xa", "XA"], &["xb"]),
    // `\`: the next character stands for itself.
    (r"\*", &["*"], &["a", r"\*", r"\a"]),
    (r"\?\$\:\<\>\(\)\[\]\{\}\,", &["?$:<>()[]{},"], &["a$:<>()[]{},"]),
    (r"app/\[id\]/*.ts", &["app/[id]/a.ts"], &["app/i/a.ts", r"app/\[id\]/a.ts"]),
    (r"{a\,b,c}", &["a,b", "c"], &["a", "b"]),
];

/// What heph does not accept as a glob. A later heph may accept one: its row then
/// goes into [`GLOBS`]. A dependency filter accepts any text, and reads one of
/// these as a literal path.
#[rustfmt::skip]
pub const NO_GLOBS: &[&str] = &[
    // `**` is a whole name, and not two in a row.
    "a**", "**a", "a/**b", "a**/b", "***", "**/**", "a/**/**/b", "*(?i)*",
    // Nor are two of `*` and `$`.
    "*$", "$*", "$$", "*{a,*b}",
    // Not closed, not opened, or empty.
    "[", "[a", "[]", "[!]", "a]", "{", "{a", "{}", "{a,}", "{,a}", "a}", "<", "<a", "<>", "a>",
    // These need a `\`, or a class around them.
    "a,b", "a:b", "a(b)", "a)", "[[]", "[]]", "[-a]", "[a-]", r"[\*]",
    // A `\` is for the characters with a meaning.
    r"a\b", r"\\", r"a\", r"\-",
    "a//b", "a/**//b", "{**,a}", "a/{**/b,c}", "{a/**,b}/c",
    "<a:2,1>", "<a:0>", "<a:,2>", "<*>", "<**>", "</>", "<a/**:1,>/b",
    "(?x)a", "(?i", "(?i)", "(?i)**", "(?i:a)",
];
