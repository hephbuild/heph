//! The one reader of heph's references in a string.
//!
//! An option string may hold references heph resolves (`${read://pkg:name}`,
//! `${resource:cpu}`), references of its driver's own (`${image_hashout}`) and
//! shell text (`${VAR:-x}`). [`read`] decides which of them a string holds,
//! for every place a string can come from, so that nothing else has to look
//! for one of heph's kinds in a string: what it finds travels as a
//! [`Template`], split into parts.
//!
//! A `${…}` of any other word is text, `${word://…}` too: a shell expands its
//! own forms, and heph cannot tell them from a misspelled reference. A driver
//! can, for its target, and [`unknown`] finds the ones it means. A string
//! that cannot be split, and in which a reference of a kind heph resolves
//! begins, is told apart ([`Read::Unsplittable`]): passed on, the target would
//! run with `${read://ver:v}` as its version, and the result would be cached
//! as a success.
//!
//! The grammar is the tokenizer's ([`crate::template`]); this module adds only
//! which outcome each string has.

use crate::template::{self, Piece, Ref};

/// A kind of `${…}` heph resolves. `docs/DEFERRED_VALUES.md` says what each
/// stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReferenceKind {
    /// `${read://…}`: the contents of a target's output.
    Read,
    /// `${runtime_read://…}`: the same, kept out of the consumer's key.
    RuntimeRead,
    /// `${src://…}`: the sandbox path of a target's output.
    Src,
    /// `${resource:<pool>}`: a share of the run's allotment.
    Resource,
    /// `${endpoint:<name>}`: the address bound for a declared endpoint.
    Endpoint,
}

impl ReferenceKind {
    /// Every kind this heph resolves.
    pub const ALL: [Self; 5] = [
        Self::Read,
        Self::RuntimeRead,
        Self::Src,
        Self::Resource,
        Self::Endpoint,
    ];

    /// The word behind the `${`.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Read => template::READ_KIND,
            Self::RuntimeRead => template::RUNTIME_READ_KIND,
            Self::Src => template::SRC_KIND,
            Self::Resource => template::RESOURCE_KIND,
            Self::Endpoint => template::ENDPOINT_KIND,
        }
    }

    fn of_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.word() == word)
    }
}

/// One reference heph resolves, as the author wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    kind: ReferenceKind,
    /// The whole form, `${` and `}` included.
    text: String,
}

impl Reference {
    /// A reference that its sender already read, for [`Template::received`].
    /// `kind` says what it is, and a `text` that has the form of another kind
    /// is refused. One that has the form of no kind of this heph contradicts
    /// nothing: a newer heph may write a kind another way.
    pub fn received(kind: ReferenceKind, text: String) -> anyhow::Result<Self> {
        let word = text
            .strip_prefix("${")
            .and_then(|body| body.split_once(':'))
            .map(|(word, _)| word);
        if let Some(said) = word.and_then(ReferenceKind::of_word) {
            anyhow::ensure!(
                said == kind,
                "{text:?} was sent as a reference of the kind `{}`, and it is one of the kind `{}`",
                kind.word(),
                said.word()
            );
        }
        Ok(Self { kind, text })
    }

    pub fn kind(&self) -> ReferenceKind {
        self.kind
    }

    /// The reference with its `${` and `}`, to quote in a message.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// What stands behind the kind's colon: an address, a pool, a name.
    pub fn arg(&self) -> &str {
        let from = "${".len() + self.kind.word().len() + ":".len();
        self.text
            .get(from..self.text.len().saturating_sub("}".len()))
            .unwrap_or_default()
    }

    /// The reference as the tokenizer gives it.
    pub fn as_ref(&self) -> Ref<'_> {
        Ref {
            kind: Some(self.kind.word()),
            arg: self.arg(),
            raw: &self.text,
        }
    }
}

/// One part of a [`Template`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Text heph does not own, byte for byte: escapes stay `$$`, and a `${…}`
    /// of the driver's own or of a shell is in here too.
    Text(String),
    Reference(Reference),
}

impl Part {
    /// The part as the author wrote it.
    pub fn text(&self) -> &str {
        match self {
            Self::Text(t) => t,
            Self::Reference(r) => &r.text,
        }
    }
}

/// An option string in which heph found at least one reference, split.
///
/// [`read`] makes one, and [`Template::received`] one that heph sent to a
/// plugin. So its parts always put together to its text and at least one of
/// them is a reference. The parts follow from the text, so the text alone is
/// what is compared, printed and encoded. A def hash takes the parts, a hashed
/// input's without its address: [`hash_text`].
#[derive(Clone)]
pub struct Template {
    text: String,
    parts: Vec<Part>,
}

impl Template {
    /// The string exactly as the author wrote it.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The string's parts, in order. No two texts are neighbours.
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    pub fn references(&self) -> impl Iterator<Item = &Reference> {
        self.parts.iter().filter_map(|p| match p {
            Part::Reference(r) => Some(r),
            Part::Text(_) => None,
        })
    }

    /// `s` split, or `None` when [`read`] has any other answer for it.
    pub fn of(s: &str) -> Option<Self> {
        match read(s) {
            Read::Template(t) => Some(t),
            Read::Unsplittable { .. } | Read::Unclosed(_) | Read::Plain => None,
        }
    }

    /// A template that another process or library split and sent. The parts are
    /// taken as they are: heph is the only reader of its references, so what
    /// receives a template never reads its text. Refused when the parts do not
    /// put together to `text`, or none is a reference. Empty texts are dropped
    /// and neighbouring ones joined, which changes nothing about either.
    pub fn received(text: String, parts: Vec<Part>) -> anyhow::Result<Self> {
        let mut rest = text.as_str();
        let mut joined: Vec<Part> = Vec::with_capacity(parts.len());
        for part in parts {
            rest = rest.strip_prefix(part.text()).ok_or_else(|| {
                anyhow::anyhow!("the parts of {text:?} do not put together to it: {part:?}")
            })?;
            match (part, joined.last_mut()) {
                (Part::Text(t), _) if t.is_empty() => {}
                (Part::Text(t), Some(Part::Text(before))) => before.push_str(&t),
                (part, _) => joined.push(part),
            }
        }
        anyhow::ensure!(
            rest.is_empty(),
            "the parts of {text:?} do not put together to it: {rest:?} is in none"
        );
        anyhow::ensure!(
            joined.iter().any(|p| matches!(p, Part::Reference(_))),
            "{text:?} was sent as a template, and none of its parts is a reference"
        );
        Ok(Self {
            text,
            parts: joined,
        })
    }

    /// The text with each reference replaced by what `value` gives for it. A
    /// value is joined in as it is and never read again, whatever it holds.
    pub fn resolve(
        &self,
        mut value: impl FnMut(&Reference) -> anyhow::Result<String>,
    ) -> anyhow::Result<String> {
        let mut out = String::with_capacity(self.text.len());
        for p in &self.parts {
            match p {
                Part::Text(t) => out.push_str(t),
                Part::Reference(r) => out.push_str(&value(r)?),
            }
        }
        Ok(out)
    }
}

/// Writes an option string into a def hash, by its parts and not by its text:
/// their number, then for each a tag, the length of its bytes and its bytes.
/// Numbers are 8 bytes, little-endian. A string without a reference is one
/// part. So `v${read://a:b}` is `2 | 0, 1, "v" | 1, 4, "read"`.
///
/// Tag 0 is text. Tag 1 is a `${read://…}` or a `${src://…}`, of which only the
/// word goes in: it is a hashed input, and its record in the cache key says
/// which content fills which place, so an address here would build a target
/// again because its producer was renamed. Tag 2 is any other reference, in
/// full: no record binds it to its place.
///
/// [`Template::of`] splits it, as it does for the input a reference becomes, so
/// a reference loses its address here only when it has that record.
pub fn hash_text<H: std::hash::Hasher>(s: &str, state: &mut H) {
    fn part<H: std::hash::Hasher>(state: &mut H, tag: u8, bytes: &str) {
        state.write(&[tag]);
        state.write(&(bytes.len() as u64).to_le_bytes());
        state.write(bytes.as_bytes());
    }
    let Some(template) = Template::of(s) else {
        state.write(&1u64.to_le_bytes());
        return part(state, 0, s);
    };
    state.write(&(template.parts.len() as u64).to_le_bytes());
    for p in &template.parts {
        match p {
            Part::Text(t) => part(state, 0, t),
            Part::Reference(r) => match r.kind {
                ReferenceKind::Read | ReferenceKind::Src => part(state, 1, r.kind.word()),
                ReferenceKind::RuntimeRead | ReferenceKind::Resource | ReferenceKind::Endpoint => {
                    part(state, 2, &r.text)
                }
            },
        }
    }
}

/// By the text, which the parts follow from.
impl PartialEq for Template {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Template {}

impl std::fmt::Debug for Template {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.text.fmt(f)
    }
}

/// What a string is to heph.
#[derive(Debug)]
pub enum Read<'a> {
    /// It holds references of this heph, and every other `${…}` in it is text.
    Template(Template),
    /// A reference of a kind heph resolves begins in it that cannot be split
    /// off: it, or a `${` before it, is not closed, or it is inside another
    /// `${…}`. `opening` is where it begins, such as `${read://`. Refused
    /// everywhere.
    Unsplittable { opening: &'a str },
    /// It has a `${` that is never closed and no reference begins in it, as
    /// in `sed 's/${/X/'`. The error is the tokenizer's.
    Unclosed(anyhow::Error),
    /// Text.
    Plain,
}

/// Read one string. Allocates nothing for a string without a `${`, and takes
/// time linear in its length.
pub fn read(s: &str) -> Read<'_> {
    if !template::has_ref(s) {
        return Read::Plain;
    }
    let pieces = match template::parse(s) {
        Ok(pieces) => pieces,
        Err(e) => {
            return match opening(s) {
                Some(opening) => Read::Unsplittable { opening },
                None => Read::Unclosed(e),
            };
        }
    };
    let mut parts = Vec::new();
    // `text_from..at` is text not pushed yet; `at` is where the piece begins.
    let (mut text_from, mut at) = (0usize, 0usize);
    let push_text = |parts: &mut Vec<Part>, from: usize, to: usize| {
        if let Some(t) = s.get(from..to).filter(|t| !t.is_empty()) {
            parts.push(Part::Text(t.to_owned()));
        }
    };
    for piece in &pieces {
        let r = match piece {
            Piece::Text(t) => {
                at += t.len();
                continue;
            }
            Piece::Escape => {
                at += "$$".len();
                continue;
            }
            Piece::Ref(r) => r,
        };
        let end = at + r.raw.len();
        if template::claims(r.kind, r.arg, template::DEFERRED_KINDS)
            && let Some(kind) = r.kind.and_then(ReferenceKind::of_word)
        {
            push_text(&mut parts, text_from, at);
            parts.push(Part::Reference(Reference {
                kind,
                text: r.raw.to_owned(),
            }));
            text_from = end;
        }
        at = end;
    }
    if parts.is_empty() {
        return Read::Plain;
    }
    push_text(&mut parts, text_from, s.len());
    Read::Template(Template {
        text: s.to_owned(),
        parts,
    })
}

/// Where the first reference of heph's begins in a string that cannot be
/// split: the `${` and what makes it a reference, `${read://` or `${resource:`.
///
/// It is a `${` with the word of a kind that names a target and `://` behind
/// it; or one with `resource:` or `endpoint:` and an argument, up to the next
/// `}` or the end, that heph claims. `$$` is skipped as a pair, so an odd
/// number of `$` before a `${` escapes it. The search goes on directly behind a
/// `${` that is no opening, so it looks inside other forms. It knows no quotes,
/// backslashes or comments.
fn opening(s: &str) -> Option<&str> {
    s.get(find_opening(s, opening_len)?)
}

/// The first `${word://…}` in `s` whose word no reference of this heph has,
/// for a target whose driver says that such a one is a mistake. `None` for
/// every other string.
///
/// The rule is a word of ASCII letters, digits and `_`, and `://` directly
/// after it, wherever it begins outside an escape: inside another `${…}` too,
/// and unclosed. A shell's own forms have something else there: `${v//a/b}`,
/// `${v:-http://x}`, `${v:1:2}`. `resource` and `endpoint` are such words as
/// well: heph has no form of them with `://`.
///
/// Up to its `}`, to quote; only what opens it if there is none on its line or
/// near.
pub fn unknown(s: &str) -> Option<&str> {
    const QUOTED: usize = 200;
    if !template::has_ref(s) {
        return None;
    }
    let opening = find_opening(s, unknown_len)?;
    let whole = s
        .get(opening.start..)
        .and_then(|rest| rest.get(..=rest.find(['}', '\n'])?))
        .filter(|whole| whole.ends_with('}') && whole.len() <= QUOTED);
    whole.or_else(|| s.get(opening))
}

/// How much of `body`, the text behind a `${`, is a word that no reference of
/// heph's with `://` has, and that `://`.
fn unknown_len(body: &str) -> Option<usize> {
    let len = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    let (word, rest) = body.split_at_checked(len)?;
    let known = template::claims(Some(word), "//", template::DEFERRED_KINDS);
    (!word.is_empty() && rest.starts_with("://") && !known).then_some(len + "://".len())
}

/// Where the first `${` is that is no escape and for which `len_of` says how
/// much of the text behind it belongs to it, and that much.
fn find_opening(s: &str, len_of: impl Fn(&str) -> Option<usize>) -> Option<std::ops::Range<usize>> {
    let mut i = 0usize;
    while let Some(pos) = s.get(i..).and_then(|rest| rest.find('$')) {
        let at = i + pos;
        let behind = s.get(at + 1..).unwrap_or_default();
        if behind.starts_with('$') {
            i = at + "$$".len();
        } else if let Some(body) = behind.strip_prefix('{') {
            if let Some(len) = len_of(body) {
                return Some(at..at + "${".len() + len);
            }
            i = at + "${".len();
        } else {
            i = at + "$".len();
        }
    }
    None
}

/// How much of `body`, the text behind a `${`, makes it an opening.
fn opening_len(body: &str) -> Option<usize> {
    let len = body
        .bytes()
        .take_while(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
        .count();
    let (word, rest) = body.split_at_checked(len)?;
    ReferenceKind::of_word(word)?;
    let arg = rest.strip_prefix(':')?;
    if arg.starts_with("//") {
        // `${resource://…}` and `${endpoint://…}` are no forms of heph's.
        return template::claims(Some(word), "//", template::DEFERRED_KINDS)
            .then_some(len + "://".len());
    }
    // No argument heph claims holds a `$`, so the search for the `}` stops at
    // one: it would run to the end of the string for every `${` otherwise.
    let end = arg.find(['}', '$']).unwrap_or(arg.len());
    let arg = arg
        .get(..end)
        .filter(|_| !arg.get(end..).is_some_and(|r| r.starts_with('$')))?;
    template::claims(Some(word), arg, template::RUNTIME_KINDS).then_some(len + ":".len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_received_template_is_the_one_that_was_sent() {
        let sent = Template::of("a $$ ${x} ${read://a:b}${src://c:d}/e").expect("a template");
        let got = Template::received(sent.text().to_owned(), sent.parts().to_vec()).expect("whole");
        assert_eq!(got.text(), sent.text());
        assert_eq!(got.parts(), sent.parts());

        // The same string, cut finer than heph cuts it.
        let text = |t: &str| Part::Text(t.to_owned());
        let r = Reference::received(ReferenceKind::Read, "${read://a:b}".to_owned()).expect("one");
        let cut = vec![text("x"), text(""), text("y"), Part::Reference(r)];
        let got = Template::received("xy${read://a:b}".to_owned(), cut).expect("whole");
        assert_eq!(
            got.parts(),
            Template::of("xy${read://a:b}").expect("a template").parts()
        );
    }

    /// Only a text in the form of another kind of this heph is refused.
    #[test]
    fn a_received_reference_is_of_the_kind_its_text_has() {
        let got = |kind, text: &str| Reference::received(kind, text.to_owned());
        for said in ReferenceKind::ALL {
            for arg in ["//a:b", "cpu", ""] {
                let text = format!("${{{}:{arg}}}", said.word());
                for kind in ReferenceKind::ALL {
                    assert_eq!(got(kind, &text).is_ok(), kind == said, "{kind:?} {text}");
                }
            }
        }
        let e = got(ReferenceKind::Read, "${runtime_read://a:b}").expect_err("another kind");
        assert_eq!(
            e.to_string(),
            "\"${runtime_read://a:b}\" was sent as a reference of the kind `read`, and it is one \
             of the kind `runtime_read`"
        );
        for text in [
            "",
            "${",
            "${}",
            "${src}",
            "${srcs://a:b}",
            "${SRC://a:b}",
            "${read+src://a:b}",
            "src://a:b",
            "$${src://a:b}",
            "${é://a:b}",
        ] {
            got(ReferenceKind::Read, text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        }
    }

    #[test]
    fn a_received_template_that_contradicts_itself_is_refused() {
        let r = || {
            let r = Reference::received(ReferenceKind::Read, "${r}".to_owned());
            Part::Reference(r.expect("a reference"))
        };
        let text = |t: &str| Part::Text(t.to_owned());
        for (name, whole, parts, says) in [
            (
                "other text",
                "a${r}",
                vec![text("b"), r()],
                "do not put together",
            ),
            (
                "too short",
                "a${r}b",
                vec![text("a"), r()],
                "\"b\" is in none",
            ),
            ("too long", "a", vec![text("a"), r()], "do not put together"),
            (
                "no reference",
                "a",
                vec![text("a")],
                "none of its parts is a reference",
            ),
            ("nothing", "", vec![], "none of its parts is a reference"),
        ] {
            let e = Template::received(whole.to_owned(), parts).expect_err(name);
            assert!(e.to_string().contains(says), "{name}: {e}");
        }
    }

    /// A row's outcome, in the words of the table.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Is {
        Split,
        Plain,
        /// Unsplittable, with the opening the message names.
        Bad(&'static str),
        /// Not closed, and no reference begins in it.
        Unclosed,
    }

    #[track_caller]
    fn check(s: &str, want: Is) {
        let got = read(s);
        let ok = match (&got, want) {
            (Read::Template(t), Is::Split) => {
                assert_eq!(t.text(), s);
                assert_eq!(
                    t.parts().iter().map(Part::text).collect::<String>(),
                    s,
                    "the parts put together are the text"
                );
                t.references().next().is_some()
            }
            (Read::Plain, Is::Plain) | (Read::Unclosed(_), Is::Unclosed) => true,
            (Read::Unsplittable { opening }, Is::Bad(want)) => *opening == want,
            _ => false,
        };
        assert!(ok, "{s:?}: want {want:?}, got {got:?}");
    }

    /// Every row of the table under "References in option strings". What a
    /// key or `transitive` makes of each outcome is the engine's part.
    #[test]
    fn read_table() {
        for s in [
            "v=${read://a:b}",
            "$$${read://a:b}",
            "echo '${read://a:b}'",
            "\\${read://a:b}",
            "${read://a:b@x=\"a}b\"}",
            "${read://a:b@x=\"${secret://y}\"}",
            "${resource:cpu}",
        ] {
            check(s, Is::Split);
        }
        for s in [
            "$${read://a:b}",
            "$$$${read://a:b}",
            "$${secret://x}",
            "${A:-$${read://a:b}}",
            "${read_x}",
            "${read-x://y}",
            "${read:-x}",
            "${resource:CPU}",
            "${ read://a:b }",
            "${READ://a:b}",
            "${x:://y}",
            "${VAR}",
            "${VAR:-x}",
            "${url:-https://a.b/c}",
            "${src:0:3}",
            "${src::3}",
            "${read//a/b}",
            "${A:-${B}}",
            "${A:-${read:-x}}",
            "${{ matrix.os }}",
            "sed 's/${/X/' $${read://a:b}",
            "//a:b}",
            "a:b}",
            // A word heph does not know, or knows in another form.
            "${secret://x}",
            "$$${secret://x}",
            "${reader://x}",
            "${resource://cpu}",
            "${endpoint://debug}",
            "${A:-${secret://x}}",
            "${A:-${resource://cpu}}",
            // No address holds a `${`.
            "${A:-${read://a:${B}}}",
        ] {
            check(s, Is::Plain);
        }
        for (s, opening) in [
            ("${A:-${read://a:b}}", "${read://"),
            ("${A:-${resource:cpu}}", "${resource:"),
            ("${secret://${read://a:b}}", "${read://"),
            ("${read://a:b", "${read://"),
            ("-j${resource:cpu", "${resource:"),
            ("sed 's/${/${read://a:b}/'", "${read://"),
            ("sed 's/${/X/' ${read://a:b}", "${read://"),
            ("${read://", "${read://"),
        ] {
            check(s, Is::Bad(opening));
        }
        for s in [
            "sed 's/${/X/'",
            "${A:-${B}",
            "${read:",
            "${resource:cpu${A}",
            "${secret://x",
            "${resource://cpu",
        ] {
            check(s, Is::Unclosed);
        }
    }

    /// A word heph does not know is text beside a reference as it is alone;
    /// a refusal wins over a reference that would split.
    #[test]
    fn beside_a_reference() {
        for s in [
            "${read://a:b} ${secret://x}",
            "${secret://x} ${read://a:b}",
            "${read://a:b} ${A:-${secret://x}}",
        ] {
            check(s, Is::Split);
            let t = Template::of(s).expect("splits");
            assert_eq!((t.parts().len(), t.references().count()), (2, 1), "{s}");
        }
        check(
            "${A:-${resource:cpu}} ${read://a:b}",
            Is::Bad("${resource:"),
        );
    }

    #[test]
    fn hostile_strings() {
        check("", Is::Plain);
        check("$", Is::Plain);
        check("${", Is::Unclosed);
        check("${}", Is::Plain);
        check("$${", Is::Plain);
        check("}${read://a:b}{", Is::Split);
        // Not ASCII around a reference, in its argument, and in its word.
        check("é→${read://a:b}→é", Is::Split);
        check("${read://é:ü}", Is::Split);
        check("${sécret://x}", Is::Plain);
        check("${é", Is::Unclosed);
        check("é${secret://é", Is::Unclosed);
        check("é${read://é", Is::Bad("${read://"));
        check("a\0\n${read://a:b}\r\n", Is::Split);

        let two = Template::of("${read://a:b}${src://c:d}").expect("splits");
        assert_eq!(two.parts().len(), 2, "no empty text between: {two:?}");
        let kinds: Vec<_> = two.references().map(Reference::kind).collect();
        assert_eq!(kinds, [ReferenceKind::Read, ReferenceKind::Src]);
        let args: Vec<_> = two.references().map(Reference::arg).collect();
        assert_eq!(args, ["//a:b", "//c:d"]);
    }

    /// 100,000 `${` in a string, in the shapes that make a reader look at the
    /// same text again for each: the counts below would take minutes if any
    /// were quadratic.
    #[test]
    fn hostile_strings_take_linear_time() {
        const N: usize = 100_000;
        let started = std::time::Instant::now();
        let pad = "X".repeat(64);
        for (open, close, want) in [
            ("${", "}", Is::Plain),
            ("${", "", Is::Unclosed),
            ("${a", "}", Is::Plain),
            ("${resource:", "", Is::Unclosed),
            ("${endpoint:", "", Is::Unclosed),
            ("${A:-", "}", Is::Plain),
            ("${A:-", "", Is::Unclosed),
        ] {
            check(
                &format!("{}{}", format!("{open}{pad}").repeat(N), close.repeat(N)),
                want,
            );
        }
        check(
            &format!("{}{}", "${read://a:".repeat(N), "}".repeat(N)),
            Is::Bad("${read://"),
        );
        check(&"${read://a:b}".repeat(N), Is::Split);
        check(&"$".repeat(N), Is::Plain);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "took {took:?}");
    }

    #[test]
    fn opening_table() {
        for (s, want) in [
            ("${read://a:b}", Some("${read://")),
            ("${runtime_read://", Some("${runtime_read://")),
            ("v=${read://a:b", Some("${read://")),
            ("${A:-${read://a:b}}", Some("${read://")),
            ("${${read://a:b}}", Some("${read://")),
            // Behind a form that is none, quotes and comments included.
            ("'${B}' # ${src://a:b}", Some("${src://")),
            ("${secret://${src://a:b}}", Some("${src://")),
            // The escape: an odd number of `$` before the `${`.
            ("$${read://a:b}", None),
            ("$$${read://a:b}", Some("${read://")),
            ("$$$${read://a:b}", None),
            ("$a${read://a:b}", Some("${read://")),
            // No word of heph's, or not its form.
            ("${secret://x}", None),
            ("${reads://x}", None),
            ("${://x}", None),
            ("${READ://x}", None),
            ("${read:/x}", None),
            ("${read//x}", None),
            ("${resource://cpu}", None),
            ("${endpoint://debug}", None),
            ("${read", None),
            ("${read:", None),
            ("${", None),
            ("$", None),
            ("", None),
            // The two old kinds, by the argument heph claims today.
            ("${resource:cpu}", Some("${resource:")),
            ("${resource:cpu", Some("${resource:")),
            ("${resource:CPU}", None),
            ("${resource:-x}", None),
            ("${resource:}", None),
            ("${resource:cpu${A}", None),
            ("${resource:cpu$", None),
            ("${resource:-${resource:cpu}", Some("${resource:")),
            ("${endpoint:debug}", Some("${endpoint:")),
            ("${endpoint:}", Some("${endpoint:")),
            ("${endpoint:", Some("${endpoint:")),
            ("${endpoint:0:3}", None),
            // `read` has no such form.
            ("${read:cpu}", None),
        ] {
            assert_eq!(opening(s), want, "{s:?}");
        }
    }

    /// What a strict target is refused for, and the near misses it is not.
    #[test]
    fn unknown_table() {
        for (s, want) in [
            ("${raed://a:b}", Some("${raed://a:b}")),
            ("x ${Read://a:b} y", Some("${Read://a:b}")),
            ("${_v2://}", Some("${_v2://}")),
            ("${1://x}", Some("${1://x}")),
            // No kind of heph's has these forms.
            ("${resource://cpu}", Some("${resource://cpu}")),
            ("${endpoint://debug}", Some("${endpoint://debug}")),
            ("${param://x}", Some("${param://x}")),
            // Inside another form, behind one, and beside heph's own.
            ("${v:-${raed://a:b}}", Some("${raed://a:b}")),
            ("${v//a/${raed://b}}", Some("${raed://b}")),
            ("${read://a:b}${raed://a:b}", Some("${raed://a:b}")),
            ("'${raed://a:b}' # c", Some("${raed://a:b}")),
            ("\\${raed://a:b}", Some("${raed://a:b}")),
            ("$$${raed://a:b}", Some("${raed://a:b}")),
            // Quoted only as far as it reads as one thing.
            ("${raed://a:b", Some("${raed://")),
            ("${raed://a\n}", Some("${raed://")),
            ("é${raed://é}", Some("${raed://é}")),
            // heph's own.
            ("${read://a:b}", None),
            ("${runtime_read://a:b}", None),
            ("${src://a:b}", None),
            ("${resource:cpu}", None),
            ("${read://a:b", None),
            // A shell's own.
            ("${v}", None),
            ("${v:-a}", None),
            ("${v/a/b}", None),
            ("${v//a/b}", None),
            ("${v//:/b}", None),
            ("${v/:\\/\\//b}", None),
            ("${v:1:2}", None),
            ("${v: //x}", None),
            ("${#v}", None),
            ("${#v://x}", None),
            ("${!v://x}", None),
            ("${v[0]://x}", None),
            ("${v:-http://x}", None),
            ("${v:-://x}", None),
            ("${v:=//x}", None),
            ("${v:+//x}", None),
            ("${v:?//x}", None),
            ("${v-a://x}", None),
            ("${v+a://x}", None),
            ("${v#a://}", None),
            ("${v##*://}", None),
            ("${v%%://*}", None),
            ("${v:-${w}}", None),
            ("${v:-${w//a/b}}", None),
            ("${v}://x", None),
            ("$v://x", None),
            ("${v", None),
            ("${v:", None),
            ("${v:/", None),
            ("${v:/x}", None),
            ("${v :// x}", None),
            ("${ v://x}", None),
            ("${é://x}", None),
            ("${://x}", None),
            ("${a.b://x}", None),
            // No `${` at all: the escape, and what a shell joins to one.
            ("$${raed://a:b}", None),
            ("$$$${raed://a:b}", None),
            ("'$''{raed://a:b}'", None),
            ("$ {raed://a:b}", None),
            ("{raed://a:b}", None),
            ("$(raed://a:b)", None),
            ("${", None),
            ("$", None),
            ("", None),
        ] {
            assert_eq!(unknown(s), want, "{s:?}");
        }
        let long = format!("${{raed://{}}}", "a".repeat(200));
        assert_eq!(unknown(&long), Some("${raed://"));
        // Every kind: a word heph knows is none in the form it knows.
        for kind in ReferenceKind::ALL {
            assert_eq!(unknown(spelling(kind)), None, "{kind:?}");
        }
    }

    /// A spelling of each kind. A kind added to the enum has to be added here.
    fn spelling(kind: ReferenceKind) -> &'static str {
        match kind {
            ReferenceKind::Read => "${read://a:b}",
            ReferenceKind::RuntimeRead => "${runtime_read://a:b}",
            ReferenceKind::Src => "${src://a:b}",
            ReferenceKind::Resource => "${resource:cpu}",
            ReferenceKind::Endpoint => "${endpoint:debug}",
        }
    }

    /// No kind that heph splits is missing in the search for one that cannot
    /// be split.
    #[test]
    fn every_kind_is_an_opening() {
        for kind in ReferenceKind::ALL {
            let s = spelling(kind);
            assert!(opening(s).is_some_and(|o| s.starts_with(o)), "{s}");
            let t = Template::of(s).unwrap_or_else(|| panic!("{s} splits"));
            assert_eq!(
                t.references().map(Reference::kind).collect::<Vec<_>>(),
                [kind]
            );
        }
        let words: Vec<_> = ReferenceKind::ALL.iter().map(|k| k.word()).collect();
        assert_eq!(words, template::DEFERRED_KINDS, "one list of kinds");
    }

    /// A value is joined in as it is: nothing in it is a reference or an
    /// escape, also where it makes one with the text beside it.
    #[test]
    fn value_is_not_parsed() {
        let t = Template::of("$$a${read://a:b}{read://c:d}${src://e:f}").expect("splits");
        for value in ["${read://x:y}", "$$", "$", "${", "}", ""] {
            let got = t.resolve(|_| Ok(value.to_owned())).expect("resolve");
            assert_eq!(got, format!("$$a{value}{{read://c:d}}{value}"));
        }
        let err = t
            .resolve(|r| anyhow::bail!("no value for {}", r.text()))
            .expect_err("a missing value fails");
        assert_eq!(err.to_string(), "no value for ${read://a:b}");
    }

    /// Reading the text parts alone gives a driver the same pieces of its own
    /// as reading the whole string: over every string of up to five tokens.
    #[test]
    fn parts_read_like_the_whole() {
        const TOKENS: [&str; 9] = [
            "$",
            "{",
            "}",
            "x",
            ":",
            "${",
            "${f}",
            "${read://a:b}",
            "${resource:cpu}",
        ];
        fn owned<'a>(s: &'a str, out: &mut Vec<Piece<'a>>) {
            out.extend(template::parse(s).expect("a part of a string that splits"));
        }
        let mut split = 0;
        for n in 1..=5u32 {
            for mut i in 0..TOKENS.len().pow(n) {
                let mut s = String::new();
                for _ in 0..n {
                    s.push_str(TOKENS[i % TOKENS.len()]);
                    i /= TOKENS.len();
                }
                let Some(t) = Template::of(&s) else {
                    continue;
                };
                split += 1;
                let mut whole = Vec::new();
                owned(&s, &mut whole);
                let mut parts = Vec::new();
                for p in t.parts() {
                    match p {
                        Part::Text(text) => owned(text, &mut parts),
                        Part::Reference(r) => parts.push(Piece::Ref(r.as_ref())),
                    }
                }
                assert_eq!(parts, whole, "{s:?}");
            }
        }
        assert!(split > 10_000, "the property was tested on {split} strings");
    }

    /// What [`hash_text`] writes, byte for byte.
    fn hashed(s: &str) -> Vec<u8> {
        struct Bytes(Vec<u8>);
        impl std::hash::Hasher for Bytes {
            fn write(&mut self, bytes: &[u8]) {
                self.0.extend_from_slice(bytes);
            }
            fn finish(&self) -> u64 {
                0
            }
        }
        let mut bytes = Bytes(Vec::new());
        hash_text(s, &mut bytes);
        bytes.0
    }

    /// Written out by hand: these bytes are in the def hash of every target
    /// with such an option, so one that changes rebuilds them all.
    #[test]
    fn the_hashed_bytes_of_an_option_string() {
        for (s, want) in [
            ("", &b"\x01\0\0\0\0\0\0\0\x00\0\0\0\0\0\0\0\0"[..]),
            ("v$$1", b"\x01\0\0\0\0\0\0\0\x00\x04\0\0\0\0\0\0\0v$$1"),
            ("${OUT}", b"\x01\0\0\0\0\0\0\0\x00\x06\0\0\0\0\0\0\0${OUT}"),
            (
                "v${read://a:b}",
                b"\x02\0\0\0\0\0\0\0\
                  \x00\x01\0\0\0\0\0\0\0v\
                  \x01\x04\0\0\0\0\0\0\0read",
            ),
            (
                "${src://a:b|g}/${OUT}${runtime_read://c:d}${resource:cpu}${endpoint:db}",
                b"\x05\0\0\0\0\0\0\0\
                  \x01\x03\0\0\0\0\0\0\0src\
                  \x00\x07\0\0\0\0\0\0\0/${OUT}\
                  \x02\x15\0\0\0\0\0\0\0${runtime_read://c:d}\
                  \x02\x0f\0\0\0\0\0\0\0${resource:cpu}\
                  \x02\x0e\0\0\0\0\0\0\0${endpoint:db}",
            ),
        ] {
            assert_eq!(hashed(s).escape_ascii().to_string(), {
                want.escape_ascii().to_string()
            });
        }
    }

    /// The address of a hashed input is left out, and nothing else is: a text
    /// that looks like what is left of a reference is still another string.
    #[test]
    fn only_the_address_of_a_hashed_input_is_left_out() {
        assert_eq!(
            hashed("${read://a:x}-${read://a:y}"),
            hashed("${read://a:y}-${read://a:x}"),
            "which one is where is in the records of the key"
        );
        let mut strings = vec![
            "read",
            "${read}",
            "${read://a:b}",
            "${src://a:b}",
            "src",
            "x${read://a:b}",
            "${read://a:b}x",
            "xread",
            "${read://a:b}${read://a:b}",
            "${read://a:b}read",
            "read${read://a:b}",
            "$${read://a:b}",
            "${runtime_read://a:b}",
            "${runtime_read://a:c}",
            "${resource:cpu}",
            "${resource:memory}",
        ];
        // The bytes of a reference, and of a whole split string, as text.
        strings.extend([
            "\u{1}\u{4}\0\0\0\0\0\0\0read",
            "\u{1}\0\0\0\0\0\0\0\u{1}\u{4}\0\0\0\0\0\0\0read",
        ]);
        let mut seen = std::collections::HashMap::new();
        for s in strings {
            if let Some(same) = seen.insert(hashed(s), s) {
                panic!("{s:?} and {same:?} hash alike");
            }
        }
    }

    /// [`read`] refuses every string the tokenizer refuses for a reference
    /// nested in another form, and agrees with it on which strings split.
    #[test]
    fn nothing_the_tokenizer_claims_is_text() {
        for s in [
            "${A:-${read://a:b}}",
            "${A:-${endpoint:dëbug}}",
            "${${${resource:cpu}}}",
            "${A:-$$${read://a:b}}",
        ] {
            assert!(template::parse(s).is_err(), "{s}");
            assert!(matches!(read(s), Read::Unsplittable { .. }), "{s}");
        }
    }
}
