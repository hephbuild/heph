//! The one `${…}` tokenizer.
//!
//! heph reads references in several places: in the presentation templates of a
//! credential and in driver options. With a parser for each place, the escapes
//! and the kind names would differ, and `${env:NAME}` could mean one thing in
//! one file and another thing in the next.
//!
//! [`parse`] only splits a string into its pieces. It accepts every kind, because
//! the valid kinds differ per caller: `file`, `field` and `helper` have a meaning
//! only inside a credential presentation. Each caller rejects the kinds it does
//! not take.
//!
//! ```text
//! $$          a literal `$`
//! ${name}     a reference with no kind
//! ${kind:arg} a reference with a kind (split at the FIRST colon)
//! ${A:-${B}}  one reference: a `}` closes the `${` it matches by depth
//! $           anything else after a `$` is a literal `$`
//! ```
//!
//! Substitution is **single-pass**: [`parse`] returns pieces of the *input*, so a
//! replacement value that contains `${` is never scanned again. Otherwise a
//! credential token that an attacker chose could read a second field.

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<'a> {
    /// Verbatim text, borrowed from the input.
    Text(&'a str),
    /// A `$$` escape. It is not part of a [`Piece::Text`], because the two
    /// consumers treat it differently.
    ///
    /// heph writes a **credential presentation** itself, so `$$` is heph's escape
    /// there and becomes `$`. A **driver option** can be shell text, where
    /// `echo tmp.$$` prints the PID, so heph must reproduce it byte for byte. As
    /// `Text("$")`, the `$$` would be lost, but only in a string that also holds a
    /// `${read://…}`.
    Escape,
    /// A `${…}` reference.
    Ref(Ref<'a>),
}

/// A parsed `${…}` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref<'a> {
    /// The part before the first `:`, or `None` when there is no colon.
    pub kind: Option<&'a str>,
    /// Everything after the first `:`, or the whole body when there is no colon.
    pub arg: &'a str,
    /// The original text, with the `${` and `}`. A caller that does not know
    /// `kind` can write the reference back unchanged.
    pub raw: &'a str,
}

/// What a `$$` escape unescapes to, for the consumers that own their document.
const DOLLAR: &str = "$";

/// The `${…}` kinds heph **resolves**.
///
/// Two places use this one list: the shared spec decoder *refuses* such a kind in
/// a field that is never substituted, and the engine walk *resolves* them. With
/// two lists, a kind missing from one would silently stay literal text.
///
/// - `read`: a producer's *contents*.
/// - `runtime_read`: the same contents, kept out of the consumer's cache key.
/// - `src`: the sandbox *path* of a producer's artifact.
/// - `resource`: a share of the run's allotment.
/// - `endpoint`: the address an invocation's client bound for a declared endpoint.
///
/// There is no `env`, because `${env:NAME}` is legal bash (`${var:offset}`) and a
/// template form that several tools use. To pass an environment value, read a
/// producer that has `pass_env`. More: `docs/DEFERRED_VALUES.md`.
pub const DEFERRED_KINDS: &[&str] = &[
    READ_KIND,
    RUNTIME_READ_KIND,
    SRC_KIND,
    RESOURCE_KIND,
    ENDPOINT_KIND,
];

/// The kinds whose value only the run itself knows: what it was granted, and what
/// its client bound. They name no target, so they add no edge and nothing of them
/// is hashed. One runtime resolver substitutes them, in heph and in a plugin.
pub const RUNTIME_KINDS: &[&str] = &[RESOURCE_KIND, ENDPOINT_KIND];

/// The kinds whose value is a producer's **contents**. The host reads them before
/// the run and substitutes them as text.
///
/// Every place that asks whether the host read a value must use this list. One
/// that checks for `read` alone would leave a `${runtime_read://…}` as literal
/// text in the command, and the run would be cached as a success.
pub const VALUE_KINDS: &[&str] = &[READ_KIND, RUNTIME_READ_KIND];

/// The contents of a producer's single output.
pub const READ_KIND: &str = "read";

/// The contents of a producer's single output, **kept out of the consumer's
/// cache key**. The producer is built and read only when the consumer runs. A
/// cache hit of the consumer keeps the value it was built with.
///
/// Use it only for a label, such as a version string. The value must never decide
/// what the run fetches or where it writes.
pub const RUNTIME_READ_KIND: &str = "runtime_read";

/// Whether `kind` is one of the [`VALUE_KINDS`].
pub fn is_value_kind(kind: &str) -> bool {
    VALUE_KINDS.contains(&kind)
}

/// The sandbox path of a producer's artifact.
pub const SRC_KIND: &str = "src";

/// A share of the run's allotment: `${resource:<pool>}`, any pool.
///
/// The argument is not an address, so [`claims`] takes a `${resource:…}` only when
/// the argument is a well-formed pool name
/// ([`is_pool_name`](crate::capacity::is_pool_name)). Every other spelling is not
/// heph's and stays unchanged: `${resource:-x}`, `${resource:CPU}`,
/// `${resource:2}`, `${resources:…}` and a bare `${resource}`.
///
/// When the def is linked, heph refuses a claimed name that is no pool the engine
/// knows. That includes bash's substring form `${resource:offset}`, because
/// `offset` is a well-formed pool name.
pub const RESOURCE_KIND: &str = "resource";

/// The address an invocation's client bound for a declared endpoint:
/// `${endpoint:<name>}`, rendered `127.0.0.1:<port>` (`docs/ATTACH.md`).
///
/// Like [`RESOURCE_KIND`] it names no target, so [`claims`] decides by the
/// argument. It claims a well-formed [`EndpointName`]. It also claims a spelling
/// that can only be a mistyped name, so that [`endpoint_name`] refuses it and it
/// never runs as text. Such an argument is empty (`${endpoint:}`, an error in bash
/// too), longer than the limit, or a name with a non-ASCII character.
///
/// Every other spelling is the shell's and stays unchanged: `${endpoint:-x}`,
/// `${endpoint:2}`, `${endpoint:0:3}`, `${endpoint:Debug}`,
/// `${endpoint:debug.port}`.
pub const ENDPOINT_KIND: &str = "endpoint";

pub use hmodel::endpoint::EndpointName;

/// Whether a `${endpoint:<arg>}` is heph's: see [`ENDPOINT_KIND`].
fn claims_endpoint(arg: &str) -> bool {
    if EndpointName::is_valid(arg) || arg.is_empty() {
        return true;
    }
    // A name, except for a character that no name holds. That is a typo, never
    // shell text: bash reads `${v:<word>}` as an arithmetic offset and fails on
    // every one of these.
    let mut chars = arg.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || !c.is_ascii())
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_') || !c.is_ascii())
}

/// The endpoint a claimed `${endpoint:…}` names. An error for a claimed spelling
/// that is no name, such as `${endpoint:}` or `${endpoint:dëbug}`.
///
/// Both the engine's walk, which refuses the def, and the runtime resolver use
/// this check.
pub fn endpoint_name(r: &Ref<'_>) -> anyhow::Result<EndpointName> {
    EndpointName::new(r.arg).map_err(|e| anyhow::anyhow!("`{}`: {e}", r.raw))
}

/// Whether `kind`'s argument is a target address. That is so for every kind heph
/// resolves, except the [`RUNTIME_KINDS`].
fn names_target(kind: &str) -> bool {
    !RUNTIME_KINDS.contains(&kind)
}

/// Whether `${kind:arg}` is one of heph's references, of a kind in `kinds`.
///
/// The kind name alone does not decide, because shells and other tools use the
/// same form. `${read:…}`, `${runtime_read:…}` and `${src:…}` name a target, and a
/// target address always begins with `//`. So the argument decides:
///
/// ```text
/// ${src://infra:v}      heph; in bash an arithmetic error, or "" for an unset `src`
/// ${runtime_read://a:b} heph; every other `runtime_read` spelling is bash's
/// ${src::3}             bash: the first three characters of $src
/// ${src:0:3}            bash: the same, with an explicit offset
/// ${src:-default}       bash: $src, or "default" when unset
/// ```
///
/// `parse_addr_with_base` also accepts the relative forms `:name` and `./`. They
/// are **not** claimed here, because `${src::3}` is common in bash. A reference
/// must name an absolute address.
///
/// The [`RUNTIME_KINDS`] name no target, so the syntax of the name decides: the
/// pool name for [`RESOURCE_KIND`], and the endpoint name for [`ENDPOINT_KIND`],
/// with the misspellings that are claimed to be refused.
///
/// Every consumer must use this one function: the spec decoder that refuses a
/// reference in an ordinary field, the engine walk that collects the edges, and
/// the substitution. Where two of them disagree, a reference silently stays text.
pub fn claims(kind: Option<&str>, arg: &str, kinds: &[&str]) -> bool {
    let Some(k) = kind.filter(|k| kinds.contains(k)) else {
        return false;
    };
    match k {
        RESOURCE_KIND => crate::capacity::is_pool_name(arg),
        ENDPOINT_KIND => claims_endpoint(arg),
        _ => arg.starts_with("//"),
    }
}

/// The first `${kind:…}` in `s` whose kind is in `kinds`.
pub fn first_ref_of<'a>(s: &'a str, kinds: &[&str]) -> Option<Ref<'a>> {
    if !has_ref(s) {
        return None;
    }
    parse(s).ok()?.into_iter().find_map(|p| match p {
        Piece::Ref(r) if claims(r.kind, r.arg, kinds) => Some(r),
        _ => None,
    })
}

/// Whether `s` holds a reference heph owns.
///
/// Also false for a string that does not tokenize. An unterminated `${` is valid
/// in shell text, as in a `run` with `sed 's/${/X/'`. Only a field that takes a
/// reference refuses it.
pub fn has_deferred_ref(s: &str) -> bool {
    if !has_ref(s) {
        return false;
    }
    let Ok(pieces) = parse(s) else {
        return false;
    };
    pieces.iter().any(|p| match p {
        Piece::Ref(r) => claims(r.kind, r.arg, DEFERRED_KINDS),
        Piece::Text(_) | Piece::Escape => false,
    })
}

/// The first reference heph owns in `s`, if any.
pub fn first_deferred_ref(s: &str) -> Option<Ref<'_>> {
    first_ref_of(s, DEFERRED_KINDS)
}

/// Split `s` into literal and reference pieces.
///
/// Fails on an unterminated `${`, and on a reference heph resolves that is nested
/// inside another `${…}`. As literal text, such a reference would reach the tool
/// that the string configures, and only that tool would report the mistake.
pub fn parse(s: &str) -> anyhow::Result<Vec<Piece<'_>>> {
    let mut out: Vec<Piece<'_>> = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut lit_start = 0usize;
    while i < bytes.len() {
        if bytes.get(i) != Some(&b'$') {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(&b'$') => {
                push_text(&mut out, s.get(lit_start..i));
                out.push(Piece::Escape);
                i += 2;
                lit_start = i;
            }
            Some(&b'{') => {
                let end = matching_close(s, i)?;
                push_text(&mut out, s.get(lit_start..i));
                let body = s.get(i + 2..end - 1).unwrap_or_default();
                let raw = s.get(i..end).unwrap_or_default();
                let (kind, arg) = match body.split_once(':') {
                    Some((k, a)) => (Some(k), a),
                    None => (None, body),
                };
                out.push(Piece::Ref(Ref { kind, arg, raw }));
                i = end;
                lit_start = i;
            }
            // Any other `$` is ordinary text, such as `$HOME` in a netrc line or
            // a price in a label.
            _ => i += 1,
        }
    }
    push_text(&mut out, s.get(lit_start..));
    Ok(out)
}

/// The index just past the `}` that closes the `${` at `open`, counting depth.
///
/// Shell brace forms nest: `${A:-${B}}` is "A, or else B" in bash. So the outer
/// form closes on the *last* `}`, not the first. The whole form is one reference
/// that heph does not own, and heph reproduces it byte for byte.
///
/// It refuses a reference heph **resolves** inside a form it does not own, such as
/// `${FOO:-${read://a:b}}`. That form is reproduced as it is, so the inner
/// reference would silently never resolve.
///
/// It uses a list of open forms and not recursion, so a string with a million `${`
/// cannot overflow the stack. Each entry is an open `${`, and whether another `${`
/// opened inside it before it closed.
fn matching_close(s: &str, open: usize) -> anyhow::Result<usize> {
    let bytes = s.as_bytes();
    let mut stack: Vec<(usize, bool)> = vec![(open, false)];
    // The first nested reference heph owns. It is reported only when the outer
    // form closes: an unterminated outer form is an error of its own.
    let mut claimed: Option<(usize, usize)> = None;
    // An address in a reference may hold a quoted arg value, as in
    // `${src://p:t@test="a}b"}`. Its `}` and `{` belong to the value. The address
    // parser says where the value ends: it begins with `"` after `=`, and `\"`
    // and `\\` are escapes.
    let names_addr = DEFERRED_KINDS.iter().filter(|k| names_target(k)).any(|k| {
        s.get(open + 2..)
            .and_then(|b| b.strip_prefix(k))
            .is_some_and(|b| b.starts_with("://"))
    });
    let mut j = open + 2;
    while let Some(&b) = bytes.get(j) {
        if names_addr && stack.len() == 1 && b == b'"' && bytes.get(j - 1) == Some(&b'=') {
            // When nothing closes the quote, nothing closes the reference either.
            j = hmodel::htaddr::quoted_span_end(s, j).unwrap_or(bytes.len());
            continue;
        }
        match (b, bytes.get(j + 1)) {
            (b'$', Some(&b'$')) => j += 2,
            (b'$', Some(&b'{')) => {
                if let Some(parent) = stack.last_mut() {
                    parent.1 = true;
                }
                stack.push((j, false));
                j += 2;
            }
            (b'}', _) => {
                let Some((start, has_child)) = stack.pop() else {
                    break;
                };
                if stack.is_empty() {
                    if let Some((a, b)) = claimed {
                        anyhow::bail!(
                            "`{inner}` is nested inside `{outer}` — heph does not expand a \
                             reference within another `${{…}}` form, and the outer one is passed \
                             through untouched, so this would never resolve. Put the reference \
                             in its own field, or write a literal `$` as `$$`",
                            inner = s.get(a..b).unwrap_or_default(),
                            outer = s.get(open..=j).unwrap_or_default(),
                        );
                    }
                    return Ok(j + 1);
                }
                // Look only at a form with no `${` inside. heph's own kinds are
                // always such a form, because an address or a pool name holds no
                // `${`. To look at the others too would scan the same text again
                // for each level of nesting.
                if claimed.is_none() && !has_child {
                    let body = s.get(start + 2..j).unwrap_or_default();
                    let (kind, arg) = match body.split_once(':') {
                        Some((k, a)) => (Some(k), a),
                        None => (None, body),
                    };
                    if claims(kind, arg, DEFERRED_KINDS) {
                        claimed = Some((start, j + 1));
                    }
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    anyhow::bail!(
        "unterminated `${{` in template {s:?} — every `${{` needs a closing `}}`, and a literal \
         `$` is written `$$`"
    )
}

fn push_text<'a>(out: &mut Vec<Piece<'a>>, t: Option<&'a str>) {
    if let Some(t) = t
        && !t.is_empty()
    {
        out.push(Piece::Text(t));
    }
}

/// True when `s` contains at least one `${…}` reference.
///
/// Cheap enough to call for every string on a parse path: it scans the string once
/// and never allocates.
pub fn has_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while let Some(pos) = s.get(i..).and_then(|r| r.find('$')) {
        let at = i + pos;
        match bytes.get(at + 1) {
            // `$$` escapes the dollar, so the `{` after it (if any) is literal.
            Some(&b'$') => i = at + 2,
            Some(&b'{') => return true,
            _ => i = at + 1,
        }
    }
    false
}

/// Substitute every reference through `resolve`, concatenating the result.
///
/// `resolve` returns the replacement text for a reference, or an error that names
/// what it does not know. A caller that accepts only a fixed set of kinds, such as
/// a credential presentation, returns the error. A caller that lets other kinds
/// through returns [`Ref::raw`].
pub fn render(
    s: &str,
    mut resolve: impl FnMut(&Ref<'_>) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    let pieces = parse(s)?;
    // The common case is a template with no references at all.
    if pieces.len() == 1
        && let Some(Piece::Text(t)) = pieces.first()
        && std::ptr::eq(*t, s)
    {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    for p in &pieces {
        match p {
            Piece::Text(t) => out.push_str(t),
            Piece::Escape => out.push_str(DOLLAR),
            Piece::Ref(r) => out.push_str(&resolve(r)?),
        }
    }
    Ok(out)
}

/// Replace only the references `want` names, and reproduce **everything else byte
/// for byte**, `$$` included.
///
/// This is for driver options, which can hold shell text: `$$` is the PID in
/// `echo tmp.$$`, `${src:0:3}` is a substring and `${FOO:-x}` is a default. That
/// text must mean the same with and without a reference beside it.
pub fn substitute(
    s: &str,
    want: &[&str],
    mut resolve: impl FnMut(&Ref<'_>) -> anyhow::Result<String>,
) -> anyhow::Result<Substituted> {
    let pieces = parse(s)?;
    // `claims`, not the kind alone: a `${resource:CPU}` or `${read:-x}` beside a
    // real reference is not heph's and is reproduced.
    if !pieces
        .iter()
        .any(|p| matches!(p, Piece::Ref(r) if claims(r.kind, r.arg, want)))
    {
        return Ok(s.to_string().into());
    }
    let mut text = String::with_capacity(s.len());
    let mut references = Vec::new();
    for p in &pieces {
        match p {
            Piece::Text(t) => text.push_str(t),
            // Not heph's escape here.
            Piece::Escape => text.push_str("$$"),
            Piece::Ref(r) if claims(r.kind, r.arg, want) => {
                let value = resolve(r)?;
                let start = text.len();
                text.push_str(&value);
                references.push(Reference {
                    written: r.raw.to_string(),
                    value: start..text.len(),
                });
            }
            Piece::Ref(r) => text.push_str(r.raw),
        }
    }
    Ok(Substituted { text, references })
}

/// A text with its references replaced, which still knows where each value is.
///
/// The values are ranges of the one text, so a large value is stored only once.
/// `Debug` shows the references as written and the length of the text. It never
/// shows a value, because a producer's contents may be a secret.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Substituted {
    text: String,
    /// In the order of the text, none inside another.
    references: Vec<Reference>,
}

#[derive(Clone, PartialEq, Eq)]
struct Reference {
    written: String,
    value: std::ops::Range<usize>,
}

/// One part of a [`Substituted`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SubstitutedPart<'a> {
    /// As the author wrote it, never empty.
    Text(&'a str),
    /// A reference as it was written, and what it stands for.
    Reference { written: &'a str, value: &'a str },
}

impl Substituted {
    /// The text with every value in it.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// See [`as_str`](Self::as_str).
    pub fn into_string(self) -> String {
        self.text
    }

    /// What the text is made of, in order.
    pub fn parts(&self) -> impl Iterator<Item = SubstitutedPart<'_>> {
        // Every range begins and ends where a whole string does, so `get` never
        // fails.
        let text = |range| self.text.get(range).unwrap_or_default();
        let starts = std::iter::once(0).chain(self.references.iter().map(|r| r.value.end));
        let ends = self.references.iter().map(|r| r.value.start);
        let ends = ends.chain(std::iter::once(self.text.len()));
        let references = self.references.iter().map(Some);
        let references = references.chain(std::iter::once(None));
        starts
            .zip(ends)
            .zip(references)
            .flat_map(move |((start, end), reference)| {
                let before = text(start..end);
                let before = (!before.is_empty()).then_some(SubstitutedPart::Text(before));
                let reference = reference.map(|r| SubstitutedPart::Reference {
                    written: &r.written,
                    value: text(r.value.clone()),
                });
                before.into_iter().chain(reference)
            })
    }
}

/// Nothing says which parts of `text` are values, so all of it is plain text.
impl From<String> for Substituted {
    fn from(text: String) -> Self {
        Self {
            text,
            references: Vec::new(),
        }
    }
}

impl PartialEq<str> for Substituted {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<&str> for Substituted {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl std::fmt::Debug for Substituted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let written: Vec<&str> = self.references.iter().map(|r| &*r.written).collect();
        f.debug_struct("Substituted")
            .field("bytes", &self.text.len())
            .field("references", &written)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(s: &str) -> Vec<(Option<String>, String)> {
        parse(s)
            .expect("parse")
            .into_iter()
            .filter_map(|p| match p {
                Piece::Ref(r) => Some((r.kind.map(str::to_string), r.arg.to_string())),
                Piece::Text(_) | Piece::Escape => None,
            })
            .collect()
    }

    /// The parts as `(as written, value)`. For a text, both are the text.
    fn parts(s: &Substituted) -> Vec<(&str, &str)> {
        s.parts()
            .map(|p| match p {
                SubstitutedPart::Text(text) => (text, text),
                SubstitutedPart::Reference { written, value } => (written, value),
            })
            .collect()
    }

    #[test]
    fn a_substituted_text_knows_its_parts() {
        let sub = |s: &str| {
            substitute(s, &[READ_KIND, RESOURCE_KIND], |r| {
                Ok(match r.arg {
                    "//a:big" => "${read://a:b}é$$".to_string(),
                    "//a:empty" => String::new(),
                    arg => arg.to_uppercase(),
                })
            })
            .expect("substitute")
        };
        let big = "${read://a:b}é$$";
        let cases: &[(&str, &[(&str, &str)])] = &[
            ("", &[]),
            (
                "plain $$ ${FOO:-x}",
                &[("plain $$ ${FOO:-x}", "plain $$ ${FOO:-x}")],
            ),
            ("${read://a:big}", &[("${read://a:big}", big)]),
            ("${read://a:empty}", &[("${read://a:empty}", "")]),
            (
                "${read://a:empty}${read://a:big}${resource:cpu}",
                &[
                    ("${read://a:empty}", ""),
                    ("${read://a:big}", big),
                    ("${resource:cpu}", "CPU"),
                ],
            ),
            (
                "é $$ ${read:-x}${read://a:big}\n${read://a:big} $",
                &[
                    ("é $$ ${read:-x}", "é $$ ${read:-x}"),
                    ("${read://a:big}", big),
                    ("\n", "\n"),
                    ("${read://a:big}", big),
                    (" $", " $"),
                ],
            ),
        ];
        for (s, want) in cases {
            let got = sub(s);
            assert_eq!(parts(&got), *want, "{s}");
            let written: String = want.iter().map(|(w, _)| *w).collect();
            assert_eq!(written, *s);
            let value: String = want.iter().map(|(_, v)| *v).collect();
            assert_eq!(got.as_str(), value);
        }
        assert_eq!(parts(&"${read://a:b}".to_string().into()).len(), 1);
    }

    #[test]
    fn a_substituted_text_shows_no_value() {
        let got = substitute(
            "k=${read://a:b}",
            &[READ_KIND],
            |_| Ok("MARKER".to_string()),
        )
        .expect("substitute");
        assert_eq!(
            format!("{got:?}"),
            r#"Substituted { bytes: 8, references: ["${read://a:b}"] }"#
        );
    }

    #[test]
    fn a_bare_name_has_no_kind() {
        assert_eq!(refs("${token}"), vec![(None, "token".to_string())]);
    }

    #[test]
    fn the_first_colon_splits_kind_from_arg() {
        // A URL has a colon of its own, and `${file:https://x}` must not split
        // there.
        assert_eq!(
            refs("${file:https://x}"),
            vec![(Some("file".to_string()), "https://x".to_string())]
        );
    }

    #[test]
    fn dollar_dollar_is_a_literal_dollar_and_does_not_open_a_reference() {
        let out = render("$${token}", |_r| panic!("must not resolve")).expect("render");
        assert_eq!(out, "${token}");
    }

    #[test]
    fn a_bare_dollar_is_literal() {
        assert_eq!(refs("costs $5 and $HOME"), vec![]);
        let out = render("costs $5", |r| {
            anyhow::bail!("a bare `$` opened a reference: {}", r.raw)
        })
        .expect("render");
        assert_eq!(out, "costs $5");
    }

    #[test]
    fn an_unterminated_reference_is_an_error() {
        let err = parse("a ${token").expect_err("must fail");
        assert!(format!("{err:#}").contains("unterminated"), "{err:#}");
    }

    #[test]
    fn substitution_is_single_pass() {
        // A secret that contains `${…}` must never be read as a reference.
        let out = render("${a}", |_r| Ok("${b}".to_string())).expect("render");
        assert_eq!(out, "${b}");
    }

    #[test]
    fn render_interleaves_text_and_references() {
        let out = render("machine ${host} login ${user}\n", |r| {
            Ok(match r.arg {
                "host" => "h".to_string(),
                "user" => "u".to_string(),
                other => panic!("unexpected {other}"),
            })
        })
        .expect("render");
        assert_eq!(out, "machine h login u\n");
    }

    /// heph writes a credential presentation itself, so `$$` is its escape there.
    /// A driver option can be shell text, where `$$` is the PID.
    #[test]
    fn an_escape_is_unescaped_by_render_and_reproduced_by_substitute() {
        assert_eq!(
            render("tmp.$$", |_r| panic!("no refs")).expect("render"),
            "tmp.$"
        );
        assert_eq!(
            substitute("tmp.$$", &["read"], |_r| panic!("no refs")).expect("sub"),
            "tmp.$$"
        );
    }

    /// Otherwise `echo tmp.$$` would print something else as soon as a reference
    /// is added to the same field.
    #[test]
    fn a_reference_elsewhere_does_not_change_what_the_rest_of_the_field_means() {
        let sub = |s: &str| {
            substitute(s, &["read"], |r| {
                assert_eq!(r.arg, "//a:b");
                Ok("V".to_string())
            })
            .expect("sub")
        };
        assert_eq!(sub("echo tmp.$$"), "echo tmp.$$");
        assert_eq!(sub("echo tmp.$$ ${read://a:b}"), "echo tmp.$$ V");
        // A form heph does not own stays exactly as written.
        assert_eq!(sub("${src:0:3} ${read://a:b}"), "${src:0:3} V");
        assert_eq!(sub("${FOO:-d} ${read://a:b}"), "${FOO:-d} V");
    }

    #[test]
    fn only_the_kind_heph_resolves_counts_as_deferred() {
        assert!(has_deferred_ref("${read://a:b}"));
        assert!(!has_deferred_ref("plain"));
        assert!(
            !has_deferred_ref("$${read://a:b}"),
            "an escaped one is text"
        );
        // heph claims `src` only in the form that names a target.
        assert!(has_deferred_ref("${src://a:b}"));
        // These are all bash, and heph claims none.
        for bash in [
            "${src:0:3}",
            "${src::3}",
            "${src::-1}",
            "${src:-d}",
            "${src:+x}",
        ] {
            assert!(!has_deferred_ref(bash), "{bash}");
        }
        // `${env:NAME}` is legal bash (`${env:offset}`) and a template form that
        // several tools use. See [`DEFERRED_KINDS`].
        assert!(!has_deferred_ref("${env:NAME}"));
        // A shell's own.
        assert!(!has_deferred_ref("${FOO:-default}"));
        assert!(!has_deferred_ref("${OUT}"));
    }

    /// heph reproduces the outer form, such as `${VAR:-default}`, as it is. So a
    /// reference inside it would silently never resolve.
    #[test]
    fn a_reference_nested_inside_another_brace_form_is_refused() {
        for s in [
            "${FOO:-${read://a:b}}",
            "x ${FOO:-${src://a:b}} y",
            "${FOO:-${BAR:-${resource:cpu}}}",
            "${FOO:-${BAR} ${read://a:b}}",
            "${read://a:${read://b:c}}",
        ] {
            let msg = format!("{:#}", parse(s).expect_err(s));
            assert!(msg.contains("nested"), "{s}: {msg}");
        }
        // The message names the inner reference and the whole outer form.
        let msg = format!("{:#}", parse("a ${FOO:-${read://a:b}} b").unwrap_err());
        assert!(
            msg.contains("`${read://a:b}` is nested inside `${FOO:-${read://a:b}}`"),
            "{msg}"
        );
        // An inner `$$` is not a reference, so it is accepted.
        parse("${FOO:-$$}").expect("an escape is not a nested reference");
        // So is a `${` *after* a complete reference.
        parse("${read://a:b} ${FOO:-d}").expect("two siblings are fine");
    }

    /// A nested shell form is one reference that heph does not own. heph
    /// reproduces it byte for byte, also beside a reference of its own.
    #[test]
    fn shell_brace_forms_nest() {
        assert_eq!(
            refs("${A:-${B}}"),
            vec![(Some("A".to_string()), "-${B}".to_string())]
        );
        let sub = |s: &str| {
            substitute(s, &[READ_KIND], |r| {
                assert_eq!(r.raw, "${read://a:b}");
                Ok("V".to_string())
            })
            .expect(s)
        };
        for shell in [
            "${INF_PUBLIC_MGMT_DOMAIN:-${INF_MGMT_DOMAIN}}",
            "${A:-${B:-${C}}}",
            "${A:+${B}x${C}}",
            "${A:-$${B}}",
            "${A:-${B}}}",
            "${src:0:${N}}",
            "${read:-${X}}",
            "${A:-${read:-x}}",
            "${A:-${read:0:3}}",
            "${A:-${resource:CPU}}",
            "${A:-${ü}}ß",
            "${A:-\n${B}\n}",
        ] {
            assert!(!has_deferred_ref(shell), "{shell}");
            assert_eq!(sub(shell), shell);
            let mixed = format!("{shell} ${{read://a:b}}");
            assert_eq!(sub(&mixed).as_str(), format!("{shell} V"), "{mixed}");
        }
        // A missing outer `}` is unterminated, not silently closed early.
        for broken in ["${A:-${B}", "${A:-${B:-${C}}", "${A:-${read://a:b}"] {
            let msg = format!("{:#}", parse(broken).expect_err(broken));
            assert!(msg.contains("unterminated"), "{broken}: {msg}");
        }
        // Deep nesting is a loop, not recursion.
        let deep = format!("{}{}", "${A:-".repeat(100_000), "}".repeat(100_000));
        assert_eq!(parse(&deep).expect("deep").len(), 1);
    }

    /// An unterminated `${` is valid in shell text. If every string field refused
    /// it, a `run` with `sed 's/${/X/'` would fail.
    #[test]
    fn a_string_that_does_not_tokenize_is_not_ours() {
        assert!(parse("sed 's/${/X/'").is_err());
        assert!(!has_deferred_ref("sed 's/${/X/'"));
        assert!(first_deferred_ref("sed 's/${/X/'").is_none());
    }

    /// heph claims `${resource:…}` only for a well-formed pool name. Every other
    /// spelling is plain text: a typo, a bash form or another kind.
    #[test]
    fn resource_references_adversarial() {
        let first = |s: &str| first_deferred_ref(s).map(|r| r.raw.to_string());
        // Claimed: an exact name.
        assert_eq!(first("${resource:cpu}").as_deref(), Some("${resource:cpu}"));
        assert!(has_deferred_ref("${resource:memory}"));
        // Any pool name is claimed, even one that the engine does not know.
        assert!(has_deferred_ref("${resource:gpu}"));
        assert!(has_deferred_ref("${resource:cpus}"));
        // Not claimed: no pool name, a bash form or another kind. `substitute`
        // reproduces them as they are, even beside a claimed one.
        for other in [
            "${resource:}",
            "${resource:1gpu}",
            "${resource:a-b}",
            "${resource:CPU}",
            "${resource:cpu:-1}",
            "${resource:-x}",
            "${resource://cpu}",
            "${resource:cpü}",
            "${resource: cpu}",
            "${resources:cpu}",
            "${resource}",
            "${Resource:cpu}",
            "$${resource:cpu}",
        ] {
            assert!(!has_deferred_ref(other), "{other}");
            let mixed = format!("{other} ${{resource:cpu}}");
            let out = substitute(&mixed, &[RESOURCE_KIND], |_| Ok("3".to_string())).unwrap();
            assert_eq!(out.as_str(), format!("{other} 3"), "{mixed}");
        }
        // Two in one value, and mixed with `read`.
        let s = "${resource:cpu}/${resource:memory} ${read://a:b}";
        let kinds: Vec<_> = parse(s)
            .unwrap()
            .into_iter()
            .filter_map(|p| match p {
                Piece::Ref(r) if claims(r.kind, r.arg, DEFERRED_KINDS) => {
                    Some(r.kind.unwrap_or_default().to_string())
                }
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["resource", "resource", "read"]);
        let out = substitute(s, &[RESOURCE_KIND, READ_KIND], |r| {
            Ok(match r.arg {
                "cpu" => "3".to_string(),
                "memory" => "1024".to_string(),
                _ => "V".to_string(),
            })
        })
        .unwrap();
        assert_eq!(out, "3/1024 V");
        // Unterminated and nested are tokenizer errors, as for every kind.
        assert!(parse("-j${resource:cpu").is_err());
        assert!(first("-j${resource:cpu").is_none());
        assert!(parse("${resource:${resource:cpu}}").is_err());
        // Non-ASCII around a reference is just text.
        assert_eq!(
            first("ü${resource:cpu}ß").as_deref(),
            Some("${resource:cpu}")
        );
    }

    /// heph claims `${endpoint:…}` for a well-formed name, and refuses a spelling
    /// that can only be a mistyped name. It reproduces every bash form byte for
    /// byte.
    #[test]
    fn endpoint_template_forms() {
        let claimed_raws = |s: &str| -> Vec<String> {
            parse(s)
                .expect(s)
                .into_iter()
                .filter_map(|p| match p {
                    Piece::Ref(r) if claims(r.kind, r.arg, DEFERRED_KINDS) => {
                        Some(r.raw.to_string())
                    }
                    _ => None,
                })
                .collect()
        };
        let sub = |s: &str| {
            substitute(s, DEFERRED_KINDS, |r| {
                assert_eq!(r.kind, Some(ENDPOINT_KIND), "{s}");
                let name = endpoint_name(r).expect("a claimed name");
                Ok(format!("127.0.0.1:{}", name.as_str().len()))
            })
            .expect(s)
        };

        // Claimed: alone, repeated in one string, inside quotes, in an env
        // value, beside another kind.
        assert!(has_deferred_ref("${endpoint:debug}"));
        assert_eq!(
            first_deferred_ref("${endpoint:debug}").map(|r| r.raw),
            Some("${endpoint:debug}")
        );
        assert_eq!(
            claimed_raws("--listen=${endpoint:debug} --also ${endpoint:debug}"),
            ["${endpoint:debug}", "${endpoint:debug}"]
        );
        assert_eq!(
            sub("--listen=${endpoint:debug} --also ${endpoint:debug}"),
            "--listen=127.0.0.1:5 --also 127.0.0.1:5"
        );
        assert_eq!(
            sub("gdbserver \"${endpoint:debug}\" '${endpoint:a_2}'"),
            "gdbserver \"127.0.0.1:5\" '127.0.0.1:3'"
        );
        assert_eq!(
            sub("DEBUG_ADDR=${endpoint:debug}"),
            "DEBUG_ADDR=127.0.0.1:5"
        );
        assert_eq!(
            claimed_raws("${endpoint:debug} -j${resource:cpu} ${src://a:b}"),
            ["${endpoint:debug}", "${resource:cpu}", "${src://a:b}"]
        );
        let max = format!("${{endpoint:a{}}}", "b".repeat(31));
        assert!(has_deferred_ref(&max), "{max}");

        // Not claimed: the shell's. They are reproduced as they are, even beside
        // a claimed one.
        for shell in [
            "${endpoint:-x}",
            "${endpoint:2}",
            "${endpoint:0:3}",
            "${endpoint:Debug}",
            "${endpoint: debug}",
            "${endpoint:debug.port}",
            "${endpoint:debug:-x}",
            "${endpoint}",
            "${endpoints:debug}",
            "${Endpoint:debug}",
            "$${endpoint:debug}",
            "${A:-${endpoint:Debug}}",
        ] {
            assert!(!has_deferred_ref(shell), "{shell}");
            assert!(first_deferred_ref(shell).is_none(), "{shell}");
            let mixed = format!("{shell} ${{endpoint:debug}}");
            assert_eq!(
                sub(&mixed).as_str(),
                format!("{shell} 127.0.0.1:5"),
                "{mixed}"
            );
        }
        // `$${endpoint:debug}` is reproduced for the shell, byte for byte.
        assert_eq!(
            substitute("echo $${endpoint:debug}", DEFERRED_KINDS, |_| {
                panic!("an escaped reference is text")
            })
            .unwrap(),
            "echo $${endpoint:debug}"
        );

        // Claimed, so they never run as text, but refused because they are no
        // names.
        let over = format!("${{endpoint:a{}}}", "b".repeat(32));
        for typo in [
            "${endpoint:}",
            "${endpoint:dëbug}",
            "${endpoint:ü}",
            "${endpoint:debug_ß}",
            over.as_str(),
        ] {
            let r = first_deferred_ref(typo).unwrap_or_else(|| panic!("{typo} is claimed"));
            let msg = format!("{:#}", endpoint_name(&r).expect_err(typo));
            assert!(msg.contains("is not an endpoint name"), "{typo}: {msg}");
            assert!(msg.contains(typo), "names the reference: {msg}");
        }
        // Unterminated and nested are tokenizer errors, as for every kind.
        for broken in ["--listen=${endpoint:debug", "${endpoint:"] {
            let msg = format!("{:#}", parse(broken).expect_err(broken));
            assert!(msg.contains("unterminated"), "{broken}: {msg}");
            assert!(first_deferred_ref(broken).is_none(), "{broken}");
        }
        for nested in [
            "${endpoint:${endpoint:debug}}",
            "${FOO:-${endpoint:debug}}",
            "${endpoint:-${endpoint:debug}}",
        ] {
            let msg = format!("{:#}", parse(nested).expect_err(nested));
            assert!(msg.contains("nested"), "{nested}: {msg}");
        }
        // Non-ASCII around a reference is just text.
        assert_eq!(sub("ü${endpoint:debug}ß"), "ü127.0.0.1:5ß");
    }

    /// heph claims `${runtime_read:…}` exactly where it claims `${read:…}`: with an
    /// absolute address, with or without `|group`. Every other spelling is plain
    /// text.
    #[test]
    fn runtime_read_references_adversarial() {
        let first = |s: &str| first_deferred_ref(s).map(|r| r.raw.to_string());
        // Claimed.
        for claimed in ["${runtime_read://a:b}", "${runtime_read://a:b|grp}"] {
            assert_eq!(first(claimed).as_deref(), Some(claimed));
            let r = first_deferred_ref(claimed).expect(claimed);
            assert_eq!(r.kind, Some(RUNTIME_READ_KIND), "{claimed}");
            assert!(is_value_kind(RUNTIME_READ_KIND));
        }
        // Not claimed: bash forms, an escape, other spellings, a similar kind.
        for other in [
            "${runtime_read}",
            "${runtime_read:}",
            "${runtime_read::3}",
            "${runtime_read:-x}",
            "${runtime_read:0:3}",
            "$${runtime_read://x:y}",
            "${ runtime_read://a:b }",
            "${RUNTIME_READ://a:b}",
            "${runtime_reads://x:y}",
            "${runtime_rea://x:y}",
        ] {
            assert!(!has_deferred_ref(other), "{other}");
            // Reproduced as it is beside a claimed one.
            let mixed = format!("{other} ${{runtime_read://a:b}}");
            let out = substitute(&mixed, DEFERRED_KINDS, |r| {
                assert_eq!(r.raw, "${runtime_read://a:b}");
                Ok("V".to_string())
            })
            .expect(other);
            assert_eq!(out.as_str(), format!("{other} V"), "{mixed}");
        }
        // `runtime_reads`, `runtime_read` and `read` are three different kinds.
        assert!(!claims(Some("runtime_reads"), "//x:y", DEFERRED_KINDS));
        assert!(!claims(Some(RUNTIME_READ_KIND), "//x:y", &[READ_KIND]));
        assert!(!claims(Some(READ_KIND), "//x:y", &[RUNTIME_READ_KIND]));
        // Nested inside another: refused, and the message names the inner one.
        let msg = format!(
            "{:#}",
            parse("${runtime_read://${read://a:b}:c}").expect_err("nested")
        );
        assert!(msg.contains("`${read://a:b}` is nested"), "{msg}");
        // A producer's bytes that look like a reference are not scanned again.
        let out = substitute("${runtime_read://a:b}", DEFERRED_KINDS, |_| {
            Ok("${read://x:y}".to_string())
        })
        .expect("sub");
        assert_eq!(out, "${read://x:y}");
        // Both copies of one reference in a field are substituted.
        let mut seen = 0;
        let out = substitute(
            "${runtime_read://a:b}-${runtime_read://a:b}",
            DEFERRED_KINDS,
            |_| {
                seen += 1;
                Ok("V".to_string())
            },
        )
        .expect("sub");
        assert_eq!(out, "V-V");
        assert_eq!(seen, 2);
    }

    #[test]
    fn has_ref_agrees_with_parse() {
        for s in [
            "",
            "plain",
            "$",
            "$$",
            "$${x}",
            "${x}",
            "a${x}b",
            "$$${x}",
            "$ {x}",
            "${x:-${y}}",
        ] {
            let parsed = parse(s)
                .map(|ps| ps.iter().any(|p| matches!(p, Piece::Ref(_))))
                .unwrap_or(true);
            assert_eq!(has_ref(s), parsed, "disagreed on {s:?}");
        }
    }
}
