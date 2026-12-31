use crate::htaddr::addr::Addr;
use crate::htpkg::{PkgBuf, join_rel_checked_pkg};
use anyhow::Context;
use nom::IResult;
use nom::Parser;
use nom::branch::alt;
use nom::bytes::complete::{tag, take_till, take_till1};
use nom::character::complete::char as nchar;
use nom::combinator::{all_consuming, map, opt};
use nom::error::{Error, ErrorKind};
use nom::multi::separated_list1;
use nom::sequence::preceded;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::BTreeMap;

impl<'de> Deserialize<'de> for Addr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        // The error quotes the input and says where it went wrong.
        parse_addr(&s).map_err(|e| serde::de::Error::custom(format!("{e:#}")))
    }
}

type R<'a, T> = IResult<&'a str, T, Error<&'a str>>;

fn pkg(i: &str) -> R<'_, &str> {
    take_till(|c: char| c == ':' || c == ' ').parse(i)
}

fn name(i: &str) -> R<'_, &str> {
    take_till1(|c: char| matches!(c, '@' | ':' | ' ' | '|')).parse(i)
}

/// Whether `c` ends the key of an arg. No key can hold such a character.
fn ends_key(c: char) -> bool {
    matches!(c, '=' | ',' | '@' | ' ' | '|' | '"')
}

fn key(i: &str) -> R<'_, &str> {
    take_till1(ends_key).parse(i)
}

fn bare_value(i: &str) -> R<'_, &str> {
    take_till1(|c: char| matches!(c, ',' | ' ' | '|' | '"')).parse(i)
}

/// A value in `"` quotes. Inside them, `\"` is a quote and `\\` is a backslash.
/// `Addr`'s `Display` escapes both, so every value it writes parses back to
/// itself. The result is borrowed unless the value holds an escape.
///
/// Any other `\` is itself. Older versions had no escapes, and a quoted value
/// they wrote still reads the same unless it holds `\\` or `\"`.
fn quoted_value(i: &str) -> R<'_, Cow<'_, str>> {
    let (body, _) = nchar('"').parse(i)?;
    let mut unescaped: Option<String> = None;
    let mut chars = body.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => {
                // `at` is the index of an ASCII `"`: both are char boundaries.
                let rest = body.get(at + 1..).unwrap_or_default();
                let v = match unescaped {
                    Some(s) => Cow::Owned(s),
                    None => Cow::Borrowed(body.get(..at).unwrap_or_default()),
                };
                return Ok((rest, v));
            }
            '\\' if matches!(chars.peek(), Some((_, '"' | '\\'))) => {
                let s =
                    unescaped.get_or_insert_with(|| body.get(..at).unwrap_or_default().to_owned());
                if let Some((_, escaped)) = chars.next() {
                    s.push(escaped);
                }
            }
            c => {
                if let Some(s) = &mut unescaped {
                    s.push(c);
                }
            }
        }
    }
    // No closing quote: fail at the end, where `nchar('"')` would have.
    Err(nom::Err::Error(Error::new(
        body.get(body.len()..).unwrap_or_default(),
        ErrorKind::Char,
    )))
}

/// `open` is the byte offset of the `"` that opens a quoted value. Returns the
/// offset just after the `"` that closes it, with the escapes of
/// [`quoted_value`], or `None` when nothing closes it. A caller that looks for
/// its own separators (`|`, `[`) in an address uses this to skip the ones inside
/// a quoted value.
pub fn quoted_span_end(s: &str, open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut j = open + 1;
    while let Some(&b) = bytes.get(j) {
        match b {
            b'"' => return Some(j + 1),
            b'\\' if matches!(bytes.get(j + 1), Some(b'"' | b'\\')) => j += 2,
            _ => j += 1,
        }
    }
    None
}

fn value(i: &str) -> R<'_, Cow<'_, str>> {
    alt((quoted_value, map(bare_value, Cow::Borrowed))).parse(i)
}

fn arg(i: &str) -> R<'_, (&str, Cow<'_, str>)> {
    let (i, k) = key(i)?;
    let (i, v) = opt(preceded(nchar('='), value)).parse(i)?;
    Ok((i, (k, v.unwrap_or_default())))
}

fn args(i: &str) -> R<'_, Vec<(&str, Cow<'_, str>)>> {
    separated_list1(nchar(','), arg).parse(i)
}

#[expect(
    clippy::type_complexity,
    reason = "tuple return mirrors grammar productions; refactoring into a struct would obscure the parser"
)]
fn addr_parser(i: &str) -> R<'_, (&str, &str, Vec<(&str, Cow<'_, str>)>)> {
    let (i, _) = tag("//").parse(i)?;
    let (i, p) = pkg(i)?;
    let (i, _) = nchar(':').parse(i)?;
    let (i, n) = name(i)?;
    let (i, a) = opt(preceded(nchar('@'), args)).parse(i)?;
    Ok((i, (p, n, a.unwrap_or_default())))
}

fn resolve_relative_pkg(base: &PkgBuf, rel: &str) -> anyhow::Result<String> {
    join_rel_checked_pkg(base.as_str(), rel)
}

pub fn parse_addr_with_base(input: &str, base: &PkgBuf) -> anyhow::Result<Addr> {
    if input.starts_with("//") {
        return parse_addr(input);
    }

    // ":name" or ":name@args"
    if input.starts_with(':') {
        return parse_addr(&format!("//{}{}", base, input));
    }

    // "./path:name" or "../path:name", optionally followed by "@args".
    //
    // The ':name' is required: "./sub" is not short for "//base/sub:sub". A bare
    // "./somefile.txt" looks the same as a filesystem path, so it must not
    // silently become a target. A caller that wants a file handles the path
    // itself.
    if input.starts_with("./") || input.starts_with("../") {
        let Some(colon_pos) = input.find(':') else {
            return Err(anyhow::anyhow!(
                "invalid address '{input}': a relative path reference must name a target, e.g. '{input}:name'"
            ));
        };
        #[expect(
            clippy::string_slice,
            reason = "index derived from ASCII char position, always a valid boundary"
        )]
        let path_part = &input[..colon_pos];
        #[expect(
            clippy::string_slice,
            reason = "index derived from ASCII char position, always a valid boundary"
        )]
        let rest = &input[colon_pos..]; // ":name" or ":name@args"
        let pkg = resolve_relative_pkg(base, path_part)?;
        return parse_addr(&format!("//{pkg}{rest}"));
    }

    // A bare "name" (no leading ':', './', '../', or '//') is ambiguous: it reads
    // like a plain identifier, but would silently resolve into the current
    // package. So a relative reference needs an explicit ':'.
    Err(anyhow::anyhow!(
        "invalid address '{input}': relative references must start with ':', './', '../', or '//'"
    ))
}

/// The characters a target name may not contain. `@`, `:`, `|` and a space are
/// separators of the address parser. `/` is refused because a name is one
/// directory of the target's cache entry (`<home>/cache/<pkg>/__target_<name>`).
/// With a `/`, the entry could be inside another target's, or `..` segments
/// could lead out of the cache.
const NAME_FORBIDDEN: &str = "a name may not contain `@`, `:`, `|`, `/` or a space";

/// Refuse a target name that is empty or holds one of [`NAME_FORBIDDEN`]'s
/// characters. The message names the character and the rule. Every other name,
/// unicode included, is valid.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        anyhow::bail!("target name cannot be empty");
    }
    // Every forbidden character is ASCII, and no byte of a multi-byte UTF-8
    // character is ASCII. So a scan of the bytes finds the same characters
    // without decoding.
    if let Some(b) = name
        .bytes()
        .find(|b| matches!(b, b'@' | b':' | b'|' | b'/' | b' '))
    {
        let what = quoted(char::from(b));
        anyhow::bail!("target name `{name}` contains {what}; {NAME_FORBIDDEN}");
    }
    Ok(())
}

/// Refuse a key of [`Addr`]'s `args` that would not parse back: an empty one, or
/// one with a character that ends a key ([`ends_key`]). This is for an address
/// that was not parsed. A value has no such rule, because `Display` can quote
/// it.
pub fn check_arg_key(key: &str) -> anyhow::Result<()> {
    if key.is_empty() {
        anyhow::bail!("the key of an arg cannot be empty");
    }
    if let Some(c) = key.chars().find(|c| ends_key(*c)) {
        anyhow::bail!(
            "the arg key `{key}` contains {}; a key may not contain `=`, `,`, `@`, `|`, `\"` or \
             a space",
            quoted(c)
        );
    }
    Ok(())
}

/// A forbidden character as a message shows it.
fn quoted(c: char) -> String {
    match c {
        ' ' => "a space".to_owned(),
        c => format!("`{c}`"),
    }
}

/// An address that the grammar refuses. The message says where:
/// "`//pkg:abc:x` is not a valid address: unexpected `:` at column 10".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddrParseError {
    /// The input, as given.
    pub input: String,
    /// The column where the parser stopped, in characters, starting at 1.
    pub column: usize,
    reason: String,
}

impl std::fmt::Display for AddrParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` is not a valid address: {}",
            self.input.escape_debug(),
            self.reason
        )
    }
}

impl std::error::Error for AddrParseError {}

impl AddrParseError {
    /// The parser stopped at `rest`, a suffix of `input`, with the error `code`.
    fn at(input: &str, rest: &str, code: Option<nom::error::ErrorKind>) -> Self {
        let offset = input.len().saturating_sub(rest.len());
        let column = input.get(..offset).map_or(0, |s| s.chars().count()) + 1;
        let reason = match rest.chars().next() {
            Some(c) if c.is_whitespace() => {
                let place = if rest.trim().is_empty() {
                    "trailing "
                } else if offset == 0 {
                    "leading "
                } else {
                    ""
                };
                format!("unexpected {place}whitespace at column {column}")
            }
            _ if code == Some(nom::error::ErrorKind::Tag) => {
                "an address starts with `//`, as in `//pkg:name`".to_owned()
            }
            Some(c) => format!("unexpected `{}` at column {column}", c.escape_debug()),
            None => match code {
                Some(nom::error::ErrorKind::Char) => {
                    format!("expected `:` and a target name at column {column}")
                }
                Some(nom::error::ErrorKind::TakeTill1) => {
                    format!("expected a target name at column {column}")
                }
                _ => format!("unexpected end at column {column}"),
            },
        };
        Self {
            input: input.to_owned(),
            column,
            reason,
        }
    }
}

pub fn parse_addr(input: &str) -> anyhow::Result<Addr> {
    let (_, (p, n, kvs)) = all_consuming(addr_parser)
        .parse(input)
        .map_err(|e| match e {
            nom::Err::Error(e) | nom::Err::Failure(e) => {
                AddrParseError::at(input, e.input, Some(e.code))
            }
            nom::Err::Incomplete(_) => AddrParseError::at(input, "", None),
        })?;

    // A `..` segment in `pkg` must stay inside the workspace root, as
    // `resolve_relative_pkg` requires for a relative reference. Without this
    // check, `//../../etc:passwd` would parse, and the paths joined from the
    // package (BUILD discovery, cache dir, sandbox dir) would leave the
    // workspace.
    let package =
        join_rel_checked_pkg("", p).with_context(|| format!("invalid address {input:?}"))?;

    let mut args = BTreeMap::new();
    for (k, v) in kvs {
        // Without this error, a key given twice, as in `@test=A,test=B`, would
        // silently keep the last value.
        if args.insert(k.to_string(), v.into_owned()).is_some() {
            anyhow::bail!(
                "`{}` is not a valid address: arg `{k}` is given more than once",
                input.escape_debug()
            );
        }
    }

    Ok(Addr::new(PkgBuf::from(package), n.to_string(), args))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Valid param values, including the ones with a bracket or a brace, which
    /// `Display` quotes.
    const ROUNDTRIP_VALUES: &[&str] = &[
        "TestCharge",
        "a\\b",
        "a,b",
        "a b",
        "A|B",
        "a@b",
        "a=b",
        "arr[0]",
        "[",
        "]",
        "{",
        "}",
        "a}b{c",
        "tests/test_invoice.py::test_total",
        "rejects \\(expired\\) codes$",
        "Test_café",
    ];

    /// This covers `parse_addr`. The tests of the other address parsers are
    /// beside them.
    #[test]
    fn param_value_roundtrips_all_parsers() {
        for v in ROUNDTRIP_VALUES {
            crate::htaddr::ParamValue::new(v).expect("a valid value");
            let a = Addr::new(
                PkgBuf::from("p"),
                "t".to_owned(),
                BTreeMap::from([
                    ("test".to_owned(), (*v).to_owned()),
                    ("v".to_owned(), "host".to_owned()),
                ]),
            );
            let shown = a.format();
            if v.contains(['[', ']', '{', '}']) {
                assert!(
                    shown.contains(&format!("test=\"{}", v.replace('\\', "\\\\"))),
                    "{shown}"
                );
            }
            assert_eq!(parse_addr(&shown).expect(&shown), a, "{shown}");
        }
    }

    #[test]
    fn a_key_given_twice_is_refused() {
        let e = parse_addr("//p:t@test=A,test=B").expect_err("duplicate");
        assert!(format!("{e:#}").contains("more than once"), "{e:#}");
    }

    #[test]
    fn test_parse_taddr_simple() {
        let input = "//pkg:name";
        let res = parse_addr(input).unwrap();
        assert_eq!(res.package, "pkg");
        assert_eq!(res.name, "name");
        assert!(res.args.is_empty());
    }

    #[test]
    fn test_parse_taddr_args() {
        let input = "//pkg:name@a=b,c=\"d e\"";
        let res = parse_addr(input).unwrap();
        assert_eq!(res.package, "pkg");
        assert_eq!(res.name, "name");
        assert_eq!(res.args.get("a").unwrap(), "b");
        assert_eq!(res.args.get("c").unwrap(), "d e");
    }

    #[test]
    fn test_parse_taddr_no_value() {
        let input = "//pkg:name@a";
        let res = parse_addr(input).unwrap();
        assert_eq!(res.args.get("a").unwrap(), "");
    }

    #[test]
    fn test_parse_addr_with_base_absolute() {
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base("//other:name", &base).unwrap();
        assert_eq!(res.package, "other");
        assert_eq!(res.name, "name");
    }

    #[test]
    fn test_parse_addr_with_base_colon_name() {
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base(":mytarget", &base).unwrap();
        assert_eq!(res.package, "base/pkg");
        assert_eq!(res.name, "mytarget");
    }

    #[test]
    fn test_parse_addr_with_base_bare_name_rejected() {
        // A bare identifier is ambiguous and must be written as `:mytarget`.
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base("mytarget", &base);
        assert!(res.is_err());
    }

    #[test]
    fn test_parse_addr_with_base_bare_name_args_rejected() {
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base("mytarget@k=v", &base);
        assert!(res.is_err());
    }

    #[test]
    fn test_parse_addr_with_base_colon_name_args() {
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base(":mytarget@k=v", &base).unwrap();
        assert_eq!(res.package, "base/pkg");
        assert_eq!(res.name, "mytarget");
        assert_eq!(res.args.get("k").unwrap(), "v");
    }

    #[test]
    fn test_parse_addr_with_base_dot_slash_requires_name() {
        // A bare "./sub" could also be a path, so it must name a target.
        let base = PkgBuf::from("a/b");
        assert!(parse_addr_with_base("./sub", &base).is_err());
    }

    #[test]
    fn test_parse_addr_with_base_dot_slash_explicit_name() {
        let base = PkgBuf::from("a/b");
        let res = parse_addr_with_base("./sub:other", &base).unwrap();
        assert_eq!(res.package, "a/b/sub");
        assert_eq!(res.name, "other");
    }

    #[test]
    fn test_parse_addr_with_base_dot_dot_slash_requires_name() {
        let base = PkgBuf::from("a/b/c");
        assert!(parse_addr_with_base("../sibling", &base).is_err());
    }

    #[test]
    fn test_parse_addr_with_base_dot_dot_slash_explicit_name_args() {
        let base = PkgBuf::from("a/b/c");
        let res = parse_addr_with_base("../sibling:sibling@k=v", &base).unwrap();
        assert_eq!(res.package, "a/b/sibling");
        assert_eq!(res.name, "sibling");
        assert_eq!(res.args.get("k").unwrap(), "v");
    }

    #[test]
    fn test_parse_addr_with_base_escapes_root_fails() {
        let base = PkgBuf::from("a");
        let res = parse_addr_with_base("../../escape:x", &base);
        assert!(res.is_err());
    }

    #[test]
    fn test_parse_taddr_empty_package() {
        let res = parse_addr("//:build_lib").unwrap();
        assert_eq!(res.package.as_str(), "");
        assert_eq!(res.name, "build_lib");
        assert!(res.args.is_empty());
    }

    #[test]
    fn test_parse_taddr_empty_package_with_args() {
        let res = parse_addr("//:build_lib@goos=linux,goarch=amd64").unwrap();
        assert_eq!(res.package.as_str(), "");
        assert_eq!(res.name, "build_lib");
        assert_eq!(res.args.get("goos").unwrap(), "linux");
        assert_eq!(res.args.get("goarch").unwrap(), "amd64");
    }

    #[test]
    fn test_parse_addr_absolute_dotdot_escapes_root_fails() {
        // A package above the workspace root would lead BUILD discovery, the cache
        // dir and the sandbox dir out of the workspace.
        let res = parse_addr("//../../etc:passwd");
        assert!(res.is_err(), "expected error, got {res:?}");
    }

    #[test]
    fn test_parse_addr_absolute_dotdot_within_bounds_normalizes() {
        // A `..` that stays inside the workspace is valid and is normalized.
        let res = parse_addr("//a/b/../c:name").unwrap();
        assert_eq!(res.package.as_str(), "a/c");
    }

    #[test]
    fn test_parse_addr_with_base_absolute_dotdot_escapes_root_fails() {
        // The absolute form goes straight to `parse_addr`, past the check in
        // `resolve_relative_pkg`. It must still be rejected.
        let base = PkgBuf::from("base/pkg");
        let res = parse_addr_with_base("//../../etc:passwd", &base);
        assert!(res.is_err(), "expected error, got {res:?}");
    }

    #[test]
    fn test_parse_taddr_invalid() {
        let cases = vec![
            "pkg:name",              // Missing //
            "//pkg name",            // Missing :
            "//pkg:",                // Empty name ident
            "//pkg:name@a=\"val",    // Unclosed quote
            "//pkg:name@a=b c",      // Unexpected space/trailing content
            "//pkg:name:",           // Unexpected space/trailing content
            "//pkg:name@a=\"v\\\"",  // The only quote is escaped: unclosed
            "//pkg:name@a=\"v\"w\"", // Content after the closing quote
        ];

        for case in cases {
            let res = parse_addr(case);
            assert!(res.is_err(), "Expected error for case: {}", case);
        }
    }

    /// Every arg value that `Display` writes parses back to the same address. A
    /// `ResultEnd` names its target by this text. If a value did not parse back,
    /// such as that of a workspace file named `a"b`, nothing could decode the
    /// event.
    #[test]
    fn display_round_trips_every_arg_value() {
        let values = [
            "",
            "plain",
            "a\"b",
            "\"",
            "\"\"",
            "\\",
            "a\\b",
            "a\\",
            "a b\\",
            "\\\"",
            "a\\\\b",
            "a\\,b,c",
            "x y",
            ",|\" \\",
            "a=b@c:d",
            "é\"ü",
            "line\nbreak\t\"tab\"",
            "dir/with \"quotes\"/file.txt",
        ];
        for v in values {
            let addr = Addr::new(
                PkgBuf::from("@heph/fs"),
                "file".to_owned(),
                BTreeMap::from([("f".to_owned(), v.to_owned())]),
            );
            let text = addr.to_string();
            let back = parse_addr(&text).unwrap_or_else(|e| panic!("{v:?} as {text:?}: {e:#}"));
            assert_eq!(back, addr, "{v:?} as {text:?}");
        }
    }

    /// `check_arg_key` accepts exactly the keys that parse back.
    #[test]
    fn an_arg_key_is_one_that_parses_back() {
        for (key, says) in [
            ("a", None),
            ("A.b-c", None),
            ("é", None),
            ("a:b/c", None),
            ("a\nb", None),
            ("", Some("the key of an arg cannot be empty")),
            ("a=b", Some("contains `=`")),
            ("a,b", Some("contains `,`")),
            ("@", Some("contains `@`")),
            ("a|", Some("contains `|`")),
            ("\"a\"", Some("contains `\"`")),
            (" a", Some("contains a space")),
        ] {
            let addr = Addr::new(
                PkgBuf::from("p"),
                "t".to_owned(),
                BTreeMap::from([(key.to_owned(), "v".to_owned())]),
            );
            let back = parse_addr(&addr.to_string()).ok();
            assert_eq!(back == Some(addr), says.is_none(), "{key:?}");
            match (check_arg_key(key), says) {
                (Ok(()), None) => {}
                (Err(e), Some(says)) => assert!(e.to_string().contains(says), "{key:?}: {e}"),
                (got, _) => panic!("{key:?}: {got:?}"),
            }
        }
    }

    /// In a quoted value, `\"` and `\\` are escapes. Any other backslash is
    /// itself, which quoted values from older versions need. A bare value has no
    /// escapes.
    #[test]
    fn quoted_value_escapes() {
        let cases = [
            (r#"//p:t@f="a\"b""#, r#"a"b"#),
            (r#"//p:t@f="a\\b""#, r"a\b"),
            (r#"//p:t@f="a\,b c""#, r"a\,b c"),
            (r#"//p:t@f="a\nb""#, r"a\nb"),
            (r#"//p:t@f="\\\"""#, r#"\""#),
            (r"//p:t@f=a\b", r"a\b"),
            (r"//p:t@f=a\\b", r"a\\b"),
        ];
        for (text, want) in cases {
            let addr = parse_addr(text).unwrap_or_else(|e| panic!("{text}: {e:#}"));
            assert_eq!(addr.args.get("f").map(String::as_str), Some(want), "{text}");
        }
    }

    fn outcome(r: anyhow::Result<Addr>) -> String {
        match r {
            Ok(a) => format!("ok {a} pkg={:?}", a.package.as_str()),
            Err(e) => format!("err {e:#}"),
        }
    }

    /// What `parse_addr` accepts, the package it normalizes to, and the exact
    /// message when it refuses. The inputs include near-miss names, empty input,
    /// non-ASCII and control bytes, and `.` and `..` segments in every position.
    #[test]
    fn parse_addr_golden() {
        let cases: &[(&str, &str)] = &[
            (
                "",
                "err `` is not a valid address: an address starts with `//`, as in `//pkg:name`",
            ),
            (
                "/",
                "err `/` is not a valid address: an address starts with `//`, as in `//pkg:name`",
            ),
            (
                "//",
                "err `//` is not a valid address: expected `:` and a target name at column 3",
            ),
            (
                "//:",
                "err `//:` is not a valid address: expected a target name at column 4",
            ),
            ("//:a", r#"ok //:a pkg="""#),
            ("//a:b", r#"ok //a:b pkg="a""#),
            ("//a/:b", r#"ok //a:b pkg="a""#),
            ("//a//b:c", r#"ok //a/b:c pkg="a/b""#),
            ("///a:b", r#"ok //a:b pkg="a""#),
            ("//a/./b:c", r#"ok //a/b:c pkg="a/b""#),
            ("//./a:b", r#"ok //a:b pkg="a""#),
            ("//.:a", r#"ok //:a pkg="""#),
            (
                "//..:a",
                r#"err invalid address "//..:a": path '..' escapes workspace root"#,
            ),
            ("//a/..:b", r#"ok //:b pkg="""#),
            (
                "//a/../..:b",
                r#"err invalid address "//a/../..:b": path 'a/../..' escapes workspace root"#,
            ),
            ("//a/b/..:c", r#"ok //a:c pkg="a""#),
            ("//a/.b:c", r#"ok //a/.b:c pkg="a/.b""#),
            ("//a/..b:c", r#"ok //a/..b:c pkg="a/..b""#),
            ("//a/b.:c", r#"ok //a/b.:c pkg="a/b.""#),
            ("//a/...:b", r#"ok //a/...:b pkg="a/...""#),
            ("//*.go/:x", r#"ok //*.go:x pkg="*.go""#),
            ("//a/:b@k=v", r#"ok //a:b@k=v pkg="a""#),
            ("//é/ü:ñ", r#"ok //é/ü:ñ pkg="é/ü""#),
            (
                "//a:b ",
                "err `//a:b ` is not a valid address: unexpected trailing whitespace at column 6",
            ),
            (
                " //a:b",
                "err ` //a:b` is not a valid address: unexpected leading whitespace at column 1",
            ),
            (
                "//a b:c",
                "err `//a b:c` is not a valid address: unexpected whitespace at column 4",
            ),
            (
                "//a:b|c",
                "err `//a:b|c` is not a valid address: unexpected `|` at column 6",
            ),
            (
                "//a:b@",
                "err `//a:b@` is not a valid address: unexpected `@` at column 6",
            ),
            (
                "//a:b@=v",
                "err `//a:b@=v` is not a valid address: unexpected `@` at column 6",
            ),
            (
                "//a:b:c",
                "err `//a:b:c` is not a valid address: unexpected `:` at column 6",
            ),
            (
                "//a::b",
                "err `//a::b` is not a valid address: unexpected `:` at column 5",
            ),
            (
                "//a\u{7}:b:c",
                "err `//a\\u{7}:b:c` is not a valid address: unexpected `:` at column 7",
            ),
            ("//pkg:name", r#"ok //pkg:name pkg="pkg""#),
            ("//pkg:nam", r#"ok //pkg:nam pkg="pkg""#),
            ("//pkg:name2", r#"ok //pkg:name2 pkg="pkg""#),
            ("//pkg/:name", r#"ok //pkg:name pkg="pkg""#),
            ("//pkg/sub:name", r#"ok //pkg/sub:name pkg="pkg/sub""#),
            ("//a\u{0}b:c", "ok //a\u{0}b:c pkg=\"a\\0b\""),
            ("//a/\u{7f}:c", "ok //a/\u{7f}:c pkg=\"a/\\u{7f}\""),
        ];
        for (input, want) in cases {
            assert_eq!(&outcome(parse_addr(input)), want, "input {input:?}");
        }
    }

    /// The typed error of `input`.
    fn refused(input: &str) -> AddrParseError {
        let e = parse_addr(input).expect_err("refused");
        e.downcast::<AddrParseError>().expect("an AddrParseError")
    }

    /// nom's own error, `Parsing Error: Error { input: ":x", code: Eof }`, does
    /// not say which character is wrong or where it is.
    #[test]
    fn malformed_addr_double_colon_points_at_column() {
        let e = refused("//pkg:abc:x");
        assert_eq!(
            e.to_string(),
            "`//pkg:abc:x` is not a valid address: unexpected `:` at column 10"
        );
        assert_eq!(e.column, 10);
    }

    /// A trailing space is easy to paste and hard to see, so the message says that
    /// it is whitespace, and where.
    #[test]
    fn malformed_addr_trailing_space() {
        let e = refused("//pkg:abc ");
        assert_eq!(
            e.to_string(),
            "`//pkg:abc ` is not a valid address: unexpected trailing whitespace at column 10"
        );
        assert_eq!(
            refused("//pkg:ab c").to_string(),
            "`//pkg:ab c` is not a valid address: unexpected whitespace at column 9"
        );
    }

    #[test]
    fn malformed_addr_pipe_out() {
        let e = refused("//p:t|out");
        assert_eq!(
            e.to_string(),
            "`//p:t|out` is not a valid address: unexpected `|` at column 6"
        );
    }

    /// The column counts characters, not bytes: `é` is one column.
    #[test]
    fn malformed_addr_unicode_column_in_chars() {
        let e = refused("//pké:né:x");
        assert_eq!(e.column, 9);
        assert_eq!(
            e.to_string(),
            "`//pké:né:x` is not a valid address: unexpected `:` at column 9"
        );
    }

    #[test]
    fn parse_addr_with_base_golden() {
        let base = PkgBuf::from("x/y");
        let bare = "relative references must start with ':', './', '../', or '//'";
        let cases: &[(&str, String)] = &[
            ("", format!("err invalid address '': {bare}")),
            (
                ":",
                "err `//x/y:` is not a valid address: expected a target name at column 7"
                    .to_string(),
            ),
            (":a", r#"ok //x/y:a pkg="x/y""#.to_string()),
            ("a", format!("err invalid address 'a': {bare}")),
            (
                "./a",
                "err invalid address './a': a relative path reference must name a target, e.g. './a:name'"
                    .to_string(),
            ),
            ("./a:b", r#"ok //x/y/a:b pkg="x/y/a""#.to_string()),
            ("../a:b", r#"ok //x/a:b pkg="x/a""#.to_string()),
            ("../../a:b", r#"ok //a:b pkg="a""#.to_string()),
            (
                "../../../a:b",
                "err path 'x/y/../../../a' escapes workspace root".to_string(),
            ),
            (".:a", format!("err invalid address '.:a': {bare}")),
            ("..:a", format!("err invalid address '..:a': {bare}")),
            ("./:a", r#"ok //x/y:a pkg="x/y""#.to_string()),
            (".//a:b", r#"ok //x/y/a:b pkg="x/y/a""#.to_string()),
            ("./a/:b", r#"ok //x/y/a:b pkg="x/y/a""#.to_string()),
            ("./a//b:c", r#"ok //x/y/a/b:c pkg="x/y/a/b""#.to_string()),
            ("./a/./b:c", r#"ok //x/y/a/b:c pkg="x/y/a/b""#.to_string()),
            ("./é:ü", r#"ok //x/y/é:ü pkg="x/y/é""#.to_string()),
            ("./*.go/:x", r#"ok //x/y/*.go:x pkg="x/y/*.go""#.to_string()),
            (":a@k=v", r#"ok //x/y:a@k=v pkg="x/y""#.to_string()),
            ("./a:b@k=v", r#"ok //x/y/a:b@k=v pkg="x/y/a""#.to_string()),
            ("../..:a", r#"ok //:a pkg="""#.to_string()),
            ("./..:a", r#"ok //x:a pkg="x""#.to_string()),
        ];
        for (input, want) in cases {
            assert_eq!(
                &outcome(parse_addr_with_base(input, &base)),
                want,
                "input {input:?}"
            );
        }
    }
}
