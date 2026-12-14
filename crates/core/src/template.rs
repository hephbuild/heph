//! The one `${…}` tokenizer.
//!
//! heph grows several places where a string carries a reference to something the
//! author did not write inline — a credential's presentation templates today,
//! driver-option references next. Left alone those become separate parsers with
//! different escapes and overlapping kind names, so that `${env:NAME}` means one
//! thing in one file and another thing two files away.
//!
//! This module is deliberately only the *tokenizer*. It says what the pieces of a
//! string are; it has no opinion about which kinds exist, because that genuinely
//! differs per site — `file`, `field` and `helper` are meaningful only inside a
//! credential presentation, and rejecting them elsewhere is the caller's job. One
//! grammar, one escape, many vocabularies.
//!
//! ```text
//! $$          a literal `$`
//! ${name}     a reference with no kind
//! ${kind:arg} a reference with a kind (split at the FIRST colon)
//! ${A:-${B}}  one reference: a `}` closes the `${` it matches by depth
//! $           anything else after a `$` is a literal `$`
//! ```
//!
//! Substitution is **single-pass** by construction: [`parse`] returns pieces of
//! the *input*, so a replacement value containing `${` is never re-scanned. That
//! matters most where the values are credential material, which an attacker-shaped
//! token could otherwise use to reach a second field.

/// One piece of a parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<'a> {
    /// Verbatim text, borrowed from the input.
    Text(&'a str),
    /// A `$$` escape, kept as its own piece rather than folded into text.
    ///
    /// Separate because the two consumers disagree about it, and both are right.
    /// A **credential presentation** is a document heph writes, so `$$` is heph's
    /// escape and unescapes to `$`. A **driver option** is somebody else's shell
    /// text — `echo tmp.$$` is the PID idiom — so heph must reproduce it byte for
    /// byte. Folding `$$` into `Text("$")` made the second impossible, and the
    /// symptom was a field whose meaning changed depending on whether a
    /// `${read://…}` happened to appear elsewhere in the same string.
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
    /// The original text including the `${` and `}`, so a caller that does not
    /// recognize `kind` can emit the reference back unchanged rather than having
    /// to reconstruct (and risk normalizing) it.
    pub raw: &'a str,
}

/// What a `$$` escape unescapes to, for the consumers that own their document.
const DOLLAR: &str = "$";

/// The `${…}` kinds heph **resolves** today.
///
/// One list, in the leaf crate, because two places consult it — the shared spec
/// decoder that *refuses* one in a field that would never substitute it, and the
/// engine walk that *resolves* them — and a kind added to one and not the other
/// fails exactly the way this mechanism exists to prevent: silently, as a
/// literal.
///
/// `read` is a producer's *contents*; `runtime_read` is the same contents kept
/// out of the consumer's cache key; `src` is the sandbox *path* of its
/// artifact; `resource` is a share of the run's allotment; `endpoint` is the
/// address an invocation's client bound for a declared endpoint. There is
/// deliberately no `env`: `${env:NAME}` is legal bash (`${var:offset}`) and a
/// template form several tools use, and the value it would have carried
/// composes from a `pass_env` producer plus `${read:}` with better provenance.
/// See `docs/DEFERRED_VALUES.md`.
pub const DEFERRED_KINDS: &[&str] = &[
    READ_KIND,
    RUNTIME_READ_KIND,
    SRC_KIND,
    RESOURCE_KIND,
    ENDPOINT_KIND,
];

/// The kinds whose value is known only to the run itself — what it was
/// granted, what its client bound — and names no target: no edge, nothing
/// hashed, substituted by the one runtime resolver on either side of the
/// plugin seam.
pub const RUNTIME_KINDS: &[&str] = &[RESOURCE_KIND, ENDPOINT_KIND];

/// The kinds whose value is a producer's **contents**: what the host reads
/// before the run and substitutes as text.
///
/// One list, because every site that asks "is this a value the host read?" has
/// to agree. A site that spelled out `read` alone, once `runtime_read` existed,
/// would leave the reference as literal text in the command and cache the run
/// as a success.
pub const VALUE_KINDS: &[&str] = &[READ_KIND, RUNTIME_READ_KIND];

/// The contents of a producer's single output.
pub const READ_KIND: &str = "read";

/// The contents of a producer's single output, **kept out of the consumer's
/// cache key**: the producer is built and read only when the consumer runs,
/// and a consumer hit keeps the value it was built with.
///
/// A label, never a selector: a stamp such as a version string, never
/// something that decides what the run fetches or where it writes.
pub const RUNTIME_READ_KIND: &str = "runtime_read";

/// Whether `kind` is one of the [`VALUE_KINDS`].
pub fn is_value_kind(kind: &str) -> bool {
    VALUE_KINDS.contains(&kind)
}

/// The sandbox path of a producer's artifact.
pub const SRC_KIND: &str = "src";

/// A share of the run's allotment: `${resource:<pool>}`, any pool.
///
/// The one kind whose argument is not an address, so [`claims`] takes a
/// `${resource:…}` only when the argument is a well-formed pool name
/// ([`is_pool_name`](crate::capacity::is_pool_name)). Any other spelling —
/// `${resource:-x}`, `${resource:CPU}`, `${resource:2}` — is somebody else's
/// text and passes through untouched, like every construct heph does not own.
/// A claimed name that is no pool the engine knows is refused when the def is
/// linked (bash's `${resource:offset}` substring form is claimed, so it is
/// refused too). `${resources:…}` and a bare `${resource}` are left alone.
pub const RESOURCE_KIND: &str = "resource";

/// The address an invocation's client bound for a declared endpoint:
/// `${endpoint:<name>}`, rendered `127.0.0.1:<port>` (`docs/ATTACH.md`).
///
/// Like [`RESOURCE_KIND`] it names no target, so [`claims`] decides by the
/// argument: a well-formed [`EndpointName`] is claimed, and so is a spelling
/// only a mistyped name takes — empty (`${endpoint:}`, a bash error anyway),
/// over the length cap, or name-shaped with a non-ASCII character — so that it
/// is refused ([`endpoint_name`]) rather than run as text. Every other spelling
/// — `${endpoint:-x}`, `${endpoint:2}`, `${endpoint:0:3}`, `${endpoint:Debug}`,
/// `${endpoint:debug.port}` — is the shell's and passes through untouched.
pub const ENDPOINT_KIND: &str = "endpoint";

pub use hmodel::endpoint::EndpointName;

/// Whether a `${endpoint:<arg>}` is heph's: see [`ENDPOINT_KIND`].
fn claims_endpoint(arg: &str) -> bool {
    if EndpointName::is_valid(arg) || arg.is_empty() {
        return true;
    }
    // Name-shaped apart from a character no name holds: a typo heph refuses,
    // never shell text (bash reads `${v:<word>}` as an arithmetic offset and
    // fails on every one of these).
    let mut chars = arg.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || !c.is_ascii())
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_') || !c.is_ascii())
}

/// The endpoint a claimed `${endpoint:…}` names, or why it names none.
///
/// The one check, shared by the engine's walk (which refuses the def) and the
/// runtime resolver: a claimed spelling that is no name (`${endpoint:}`,
/// `${endpoint:dëbug}`) is refused here rather than run as text.
pub fn endpoint_name(r: &Ref<'_>) -> anyhow::Result<EndpointName> {
    EndpointName::new(r.arg).map_err(|e| anyhow::anyhow!("`{}`: {e}", r.raw))
}

/// Whether `kind`'s argument is a target address. Every kind heph resolves
/// but the [`RUNTIME_KINDS`] names one.
fn names_target(kind: &str) -> bool {
    !RUNTIME_KINDS.contains(&kind)
}

/// Whether a `${kind:arg}` whose kind heph owns is *this* `${…}`.
///
/// The kind name alone is not enough, because the shells and tools whose syntax
/// shares this shape are not going away. `${read:…}` and `${src:…}` name a
/// target, and a target address always begins `//` — so the discriminator is the
/// argument, and it is exact rather than heuristic:
///
/// ```text
/// ${src://infra:v}   heph — a bash arithmetic error, or "" for an unset `src`
/// ${runtime_read://a:b} heph; every other `runtime_read` spelling is bash's
/// ${src::3}          bash — the first three characters of $src
/// ${src:0:3}         bash — the same, spelled with an explicit offset
/// ${src:-default}    bash — $src, or "default" when unset
/// ```
///
/// The `:name` and `./` relative forms `parse_addr_with_base` accepts are
/// deliberately **not** claimed: `${src::3}` is the exact text of a real bash
/// idiom, and no diagnostic is worth taking it over. A reference names an
/// absolute address.
///
/// One predicate, every consumer — the spec decoder that refuses one in an
/// ordinary field, the engine walk that collects the edges, and the substitution
/// that fills them in. Two answers to "is this heph's?" is the silent
/// misclassification this module exists to prevent.
///
/// The [`RUNTIME_KINDS`] are the exception: they name no target, so the
/// discriminator is the name syntax — the pool name for [`RESOURCE_KIND`],
/// the endpoint name (plus its refused near-misses) for [`ENDPOINT_KIND`].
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

/// Whether `s` carries a reference heph owns.
///
/// False for a string with no `${…}` at all, for one whose kinds are all
/// somebody else's, and — deliberately — for one that does not tokenize. An
/// unterminated `${` is a shell program's business until it appears in a field
/// that actually takes a reference; refusing it everywhere would fail a `run`
/// containing `sed 's/${/X/'`, which has nothing to do with this.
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
/// Fails only on an unterminated `${`, which is always a typo: silently treating
/// it as literal text would put the reference into whatever the string configures,
/// and the author would find out from the tool rather than from heph.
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
            // A bare `$` is ordinary text — `$HOME` in a netrc line, a price in a
            // label. Only `$$` and `${` mean anything.
            _ => i += 1,
        }
    }
    push_text(&mut out, s.get(lit_start..));
    Ok(out)
}

/// The index just past the `}` that closes the `${` at `open`, counting depth.
///
/// Shell brace forms nest — `${A:-${B}}` is bash's "A, or else B" — so the
/// outer form closes on the *last* `}`, not the first. Closing on the first
/// split it into kind `A`, arg `-${B` and a stray `}`, which is why nesting was
/// once refused outright; matched by depth, the whole form is one reference
/// heph does not own, reproduced byte for byte like any other.
///
/// The one nesting still refused is a reference heph **resolves** inside one it
/// does not: `${FOO:-${read://a:b}}` is reproduced verbatim as `FOO`'s, so the
/// inner reference would never resolve and never complain. Loud, because the
/// silent version is indistinguishable from working.
///
/// A stack rather than recursion, so a string of a million `${` cannot
/// overflow the stack; each entry is an open `${` and whether a `${` opened
/// inside it before it closed.
fn matching_close(s: &str, open: usize) -> anyhow::Result<usize> {
    let bytes = s.as_bytes();
    let mut stack: Vec<(usize, bool)> = vec![(open, false)];
    // The first nested reference heph owns, reported once the outer form's
    // extent is known — an unterminated outer is reported as that instead.
    let mut claimed: Option<(usize, usize)> = None;
    // A reference naming an address (`${src://p:t@test="a}b"}`) may carry a
    // quoted arg value, whose `}` and `{` are the value's: skipped by the
    // address parser's own span (`"` after `=`, `\"` and `\\` escaped).
    // Every kind heph resolves names an address but the runtime ones.
    let names_addr = DEFERRED_KINDS.iter().filter(|k| names_target(k)).any(|k| {
        s.get(open + 2..)
            .and_then(|b| b.strip_prefix(k))
            .is_some_and(|b| b.starts_with("://"))
    });
    let mut j = open + 2;
    while let Some(&b) = bytes.get(j) {
        if names_addr && stack.len() == 1 && b == b'"' && bytes.get(j - 1) == Some(&b'=') {
            // Never closed: nothing closes the reference either.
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
                // An innermost reference: the only shape heph's own kinds take,
                // since an address or a pool name holds no `${`.
                let body = s.get(start + 2..j).unwrap_or_default();
                let (kind, arg) = match body.split_once(':') {
                    Some((k, a)) => (Some(k), a),
                    None => (None, body),
                };
                if claimed.is_none() && !has_child && claims(kind, arg, DEFERRED_KINDS) {
                    claimed = Some((start, j + 1));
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
/// Cheap enough to call per string on a parse path: it is a single `memchr`-shaped
/// scan and returns on the first hit, so the overwhelmingly common "no references
/// anywhere" case never allocates.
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
/// `resolve` returns the replacement text for a reference, or an error naming
/// what it did not recognize. Returning an error rather than the original text is
/// the right default for a *closed* vocabulary like a credential presentation; a
/// caller with an open one passes back [`Ref::raw`].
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

/// Replace only the references `want` names, reproducing **everything else byte
/// for byte** — `$$` included.
///
/// This is the driver-option half of the split. A driver option is somebody
/// else's text: `echo tmp.$$` is the shell's PID idiom, `${src:0:3}` is bash
/// substring expansion, `${FOO:-x}` is a default. heph replaces the one
/// construct it owns and touches nothing else, so a field's meaning does not
/// change depending on whether a reference happens to appear elsewhere in it.
pub fn substitute(
    s: &str,
    want: &[&str],
    mut resolve: impl FnMut(&Ref<'_>) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    let pieces = parse(s)?;
    // `claims`, not the kind alone: `${resource:cpus}` or `${read:-x}` beside a
    // real reference is somebody else's text and is reproduced, not resolved.
    if !pieces
        .iter()
        .any(|p| matches!(p, Piece::Ref(r) if claims(r.kind, r.arg, want)))
    {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    for p in &pieces {
        match p {
            Piece::Text(t) => out.push_str(t),
            // Verbatim: not heph's escape here.
            Piece::Escape => out.push_str("$$"),
            Piece::Ref(r) if claims(r.kind, r.arg, want) => {
                out.push_str(&resolve(r)?);
            }
            Piece::Ref(r) => out.push_str(r.raw),
        }
    }
    Ok(out)
}

/// Whether a deferrable field takes `${runtime_read://…}` besides
/// `${read://…}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeRead<'a> {
    /// It does: the field is a label (a version stamped into an image, an env
    /// value), and an artifact keeping the value it was built with is what the
    /// author accepts by writing one.
    Allow,
    /// It does not, for the reason given: a clause completing "kept out of the
    /// cache key, and …", saying what the field selects.
    Refuse(&'a str),
}

/// What a `${…}` heph does not own means in a deferrable field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreign<'a> {
    /// Text, reproduced byte for byte, as it was before the field was
    /// deferrable: a value field (an env value, a build arg) whose text is
    /// somebody else's and may hold `${HOME}` or an unterminated `${`.
    Text,
    /// Refused wherever it appears, with a reference beside it or not: a
    /// reference-shaped field (a url, an image reference, a flake reference)
    /// in which no `${…}` means anything, so one is a typo (`${reads://…}`).
    /// `own` names the bare `${name}`s the driver substitutes itself, which
    /// are taken (`${image_hashout}` in a push's `ref`).
    Refuse {
        /// The bare `${name}`s the driver substitutes itself.
        own: &'a [&'a str],
    },
}

/// Which `${…}` a deferrable field takes. `${read://…}` always; `$$` is always
/// text, reproduced verbatim whether or not a reference appears; `${src:}`,
/// `${resource:}` and `${endpoint:}` never.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldPolicy<'a> {
    pub runtime_read: RuntimeRead<'a>,
    pub foreign: Foreign<'a>,
}

/// Refuse, at parse, a `${…}` that deferrable field `field` does not take, per
/// `policy`. `Ok(true)` when `raw` holds a `${read://…}` (or an allowed
/// `${runtime_read://…}`), so its value is known only at run.
///
/// The one answer to "which kinds does this field take?", so two fields of the
/// same shape cannot disagree about `$$` or a stray `${FOO}`. `field` is only
/// formatted on refusal: pass `&format_args!("env.{k}")` for an entry.
///
/// - `${src:}` is a path in this run's sandbox: gone once the run ends, and
///   never a value a field configures.
/// - `${resource:}` / `${endpoint:}` are this run's allotment and the address
///   its client bound: what a target produces must not depend on them.
pub fn check_field_kinds(
    field: &dyn std::fmt::Display,
    raw: &str,
    policy: &FieldPolicy<'_>,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let pieces = match policy.foreign {
        // Text that does not tokenize is text too: only a reference heph owns
        // makes the field's text matter.
        Foreign::Text if !has_deferred_ref(raw) => return Ok(false),
        Foreign::Refuse { .. } if !has_ref(raw) => return Ok(false),
        Foreign::Text | Foreign::Refuse { .. } => {
            parse(raw).with_context(|| format!("parse `{field}`"))?
        }
    };
    let mut holds = false;
    for piece in &pieces {
        let Piece::Ref(r) = piece else {
            // Text, and `$$`: reproduced verbatim by the substitution.
            continue;
        };
        if claims(r.kind, r.arg, &[READ_KIND]) {
            holds = true;
            continue;
        }
        if claims(r.kind, r.arg, &[RUNTIME_READ_KIND]) {
            match policy.runtime_read {
                RuntimeRead::Allow => {
                    holds = true;
                    continue;
                }
                RuntimeRead::Refuse(why) => anyhow::bail!(
                    "`{field}` holds `{}`: `${{runtime_read://…}}` is kept out of the cache key, \
                     and {why}. A runtime read is a label, never a selector: use \
                     `${{read://pkg:name}}`",
                    r.raw
                ),
            }
        }
        if claims(r.kind, r.arg, &[SRC_KIND]) {
            anyhow::bail!(
                "`{field}` holds `{}`: `${{src://…}}` is a path in this run's sandbox, gone once \
                 it ends, and never what `{field}` configures. Use `${{read://pkg:name}}` for a \
                 producer's contents",
                r.raw
            );
        }
        if claims(r.kind, r.arg, &[RESOURCE_KIND]) {
            anyhow::bail!(
                "`{field}` holds `{}`: `${{resource:…}}` is this run's allotment, and what a \
                 target produces must not depend on it",
                r.raw
            );
        }
        if claims(r.kind, r.arg, &[ENDPOINT_KIND]) {
            anyhow::bail!(
                "`{field}` holds `{}`: `${{endpoint:…}}` is the address an invocation's client \
                 bound, and what a target produces must not depend on it",
                r.raw
            );
        }
        // A kind added to `DEFERRED_KINDS` and not yet classified here: refused
        // rather than passed through as text.
        if claims(r.kind, r.arg, DEFERRED_KINDS) {
            anyhow::bail!(
                "`{field}` holds `{}`, a reference `{field}` does not take: use \
                 `${{read://pkg:name}}` for a producer's contents",
                r.raw
            );
        }
        match policy.foreign {
            Foreign::Text => {}
            Foreign::Refuse { own } if r.kind.is_none() && own.contains(&r.arg) => {}
            Foreign::Refuse { own } => {
                let mut takes = String::from("`${read://pkg:name}` for a target's output");
                if policy.runtime_read == RuntimeRead::Allow {
                    takes.push_str(", `${runtime_read://pkg:name}` for one kept out of the key");
                }
                for name in own {
                    takes.push_str(", `${");
                    takes.push_str(name);
                    takes.push_str("}`");
                }
                anyhow::bail!(
                    "`{field}` holds `{}`, which nothing substitutes: `{field}` takes only \
                     {takes}",
                    r.raw
                );
            }
        }
    }
    Ok(holds)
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

    #[test]
    fn a_bare_name_has_no_kind() {
        assert_eq!(refs("${token}"), vec![(None, "token".to_string())]);
    }

    #[test]
    fn the_first_colon_splits_kind_from_arg() {
        // A URL as the arg is the case that makes "first colon" load-bearing:
        // `${file:https://x}` must not split at the scheme's colon.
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
        // The property that matters when the values are secrets: material that
        // happens to contain `${…}` is never re-interpreted.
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

    /// The two consumers disagree about `$$`, and both are right: a credential
    /// presentation is heph's own document, a driver option is somebody else's
    /// shell text.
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

    /// The bug this split exists to remove: a field whose meaning changed
    /// depending on whether a reference happened to be elsewhere in the string.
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
        // …and a kind heph does not own is left exactly as written.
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
        // `src` is live too, and only in the shape that names a target.
        assert!(has_deferred_ref("${src://a:b}"));
        // Bash, every one of them, and heph claims none.
        for bash in [
            "${src:0:3}",
            "${src::3}",
            "${src::-1}",
            "${src:-d}",
            "${src:+x}",
        ] {
            assert!(!has_deferred_ref(bash), "{bash}");
        }
        // `${env:NAME}` is not heph's syntax at all: it is legal bash
        // (`${env:offset}`) and a template form several tools use, and the value
        // it would have carried composes from a `pass_env` producer plus
        // `${read:}` — see docs/DEFERRED_VALUES.md.
        assert!(!has_deferred_ref("${env:NAME}"));
        // Somebody else's, always.
        assert!(!has_deferred_ref("${FOO:-default}"));
        assert!(!has_deferred_ref("${OUT}"));
    }

    /// `${VAR:-default}` is the commonest bash brace form there is, and the
    /// outer form is reproduced verbatim — so a reference heph resolves inside
    /// one would silently never resolve.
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
        // An inner `$$` is not a reference and does not trip it.
        parse("${FOO:-$$}").expect("an escape is not a nested reference");
        // Neither does a `${` that is merely *after* a complete reference.
        parse("${read://a:b} ${FOO:-d}").expect("two siblings are fine");
    }

    /// Shell nesting heph does not own is one reference, closed by depth, and
    /// reproduced byte for byte — beside a real reference too.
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
            assert_eq!(sub(&mixed), format!("{shell} V"), "{mixed}");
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

    /// An unterminated `${` is a shell program's business. Refusing it in every
    /// string field would fail a `run` containing `sed 's/${/X/'`, which has
    /// nothing to do with deferred values.
    #[test]
    fn a_string_that_does_not_tokenize_is_not_ours() {
        assert!(parse("sed 's/${/X/'").is_err());
        assert!(!has_deferred_ref("sed 's/${/X/'"));
        assert!(first_deferred_ref("sed 's/${/X/'").is_none());
    }

    /// `${resource:…}` is claimed only for an exact name; every other spelling —
    /// a typo, a bash form, another kind — is somebody else's text.
    #[test]
    fn resource_references_adversarial() {
        let first = |s: &str| first_deferred_ref(s).map(|r| r.raw.to_string());
        // Claimed: an exact name.
        assert_eq!(first("${resource:cpu}").as_deref(), Some("${resource:cpu}"));
        assert!(has_deferred_ref("${resource:memory}"));
        // Any pool name is claimed, a custom one or one no engine knows.
        assert!(has_deferred_ref("${resource:gpu}"));
        assert!(has_deferred_ref("${resource:cpus}"));
        // Not claimed — not a pool name, a bash form, another kind — and
        // reproduced verbatim by `substitute`, even beside a claimed one.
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
            assert_eq!(out, format!("{other} 3"), "{mixed}");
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

    /// `${endpoint:…}` is claimed for a well-formed name, refused for a
    /// spelling only a mistyped name takes, and every bash form is the
    /// shell's, reproduced byte for byte.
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

        // Not claimed: the shell's, reproduced verbatim even beside a claimed
        // one.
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
            assert_eq!(sub(&mixed), format!("{shell} 127.0.0.1:5"), "{mixed}");
        }
        // `$${endpoint:debug}` is reproduced for the shell, byte for byte.
        assert_eq!(
            substitute("echo $${endpoint:debug}", DEFERRED_KINDS, |_| {
                panic!("an escaped reference is text")
            })
            .unwrap(),
            "echo $${endpoint:debug}"
        );

        // Refused: claimed, so never run as text, and no name.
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

    /// `${runtime_read:…}` is claimed exactly where `${read:…}` is — an absolute
    /// address, with or without `|group` — and every other spelling is
    /// somebody else's text.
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
        // Not claimed: bash forms, an escape, other spellings, a near-miss kind.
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
            // Reproduced verbatim beside a claimed one.
            let mixed = format!("{other} ${{runtime_read://a:b}}");
            let out = substitute(&mixed, DEFERRED_KINDS, |r| {
                assert_eq!(r.raw, "${runtime_read://a:b}");
                Ok("V".to_string())
            })
            .expect(other);
            assert_eq!(out, format!("{other} V"), "{mixed}");
        }
        // `runtime_reads` does not collide with `read` either way.
        assert!(!claims(Some("runtime_reads"), "//x:y", DEFERRED_KINDS));
        assert!(!claims(Some(RUNTIME_READ_KIND), "//x:y", &[READ_KIND]));
        assert!(!claims(Some(READ_KIND), "//x:y", &[RUNTIME_READ_KIND]));
        // Nested inside another: refused, naming the inner reference.
        let msg = format!(
            "{:#}",
            parse("${runtime_read://${read://a:b}:c}").expect_err("nested")
        );
        assert!(msg.contains("`${read://a:b}` is nested"), "{msg}");
        // A producer's bytes that look like a reference are never re-scanned.
        let out = substitute("${runtime_read://a:b}", DEFERRED_KINDS, |_| {
            Ok("${read://x:y}".to_string())
        })
        .expect("sub");
        assert_eq!(out, "${read://x:y}");
        // The same reference twice in one field: both substituted.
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

    const VALUE: FieldPolicy<'static> = FieldPolicy {
        runtime_read: RuntimeRead::Allow,
        foreign: Foreign::Text,
    };
    const SELECTOR: FieldPolicy<'static> = FieldPolicy {
        runtime_read: RuntimeRead::Refuse("it selects what is fetched"),
        foreign: Foreign::Refuse { own: &[] },
    };
    const OWN: FieldPolicy<'static> = FieldPolicy {
        runtime_read: RuntimeRead::Refuse("it selects what is pushed"),
        foreign: Foreign::Refuse {
            own: &["image_hashout"],
        },
    };

    /// `Ok(holds)` or the refusal's text.
    fn kinds(raw: &str, policy: &FieldPolicy<'_>) -> Result<bool, String> {
        check_field_kinds(&format_args!("f.k"), raw, policy).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn a_field_takes_what_its_policy_says() {
        // (input, value policy, selector policy): `Ok(holds)`, or `Err(a
        // substring of the refusal)`.
        type Want = Result<bool, &'static str>;
        let cases: &[(&str, Want, Want)] = &[
            ("plain", Ok(false), Ok(false)),
            ("", Ok(false), Ok(false)),
            // `$$` is text, alone or beside a reference.
            ("a$$b", Ok(false), Ok(false)),
            ("a$$b${read://x:y}", Ok(true), Ok(true)),
            ("${read://x:y}", Ok(true), Ok(true)),
            // A foreign `${…}`: text in a value, a typo in a selector.
            (
                "${FOO}",
                Ok(false),
                Err("`${FOO}`, which nothing substitutes"),
            ),
            (
                "${FOO}/${read://x:y}",
                Ok(true),
                Err("`${FOO}`, which nothing substitutes"),
            ),
            // bash substring of `$src`: not heph's.
            ("${src:0:3}", Ok(false), Err("which nothing substitutes")),
            (
                "${src:0:3}${read://x:y}",
                Ok(true),
                Err("which nothing substitutes"),
            ),
            // Near-miss kinds are not heph's either.
            (
                "${reads://x:y}",
                Ok(false),
                Err("`${reads://x:y}`, which nothing"),
            ),
            ("${read:x:y}", Ok(false), Err("which nothing substitutes")),
            (
                "${resource:CPU}",
                Ok(false),
                Err("which nothing substitutes"),
            ),
            // Unterminated: text in a value, refused naming the field in a
            // selector.
            ("a${b", Ok(false), Err("parse `f.k`")),
            ("${read://x:y}${", Ok(false), Err("parse `f.k`")),
            // runtime_read per policy.
            (
                "${runtime_read://x:y}",
                Ok(true),
                Err("it selects what is fetched"),
            ),
            // Refused everywhere.
            (
                "${src://x:y}",
                Err("`${src://x:y}`: `${src://…}`"),
                Err("sandbox"),
            ),
            (
                "v-${resource:cpu}",
                Err("`${resource:…}`"),
                Err("allotment"),
            ),
            ("${endpoint:debug}", Err("`${endpoint:…}`"), Err("client")),
            ("${endpoint:}", Err("`${endpoint:…}`"), Err("client")),
        ];
        for (raw, value, selector) in cases {
            for (policy, want) in [(&VALUE, value), (&SELECTOR, selector)] {
                let got = kinds(raw, policy);
                match (want, &got) {
                    (Ok(w), Ok(g)) => assert_eq!(w, g, "{raw:?} under {policy:?}"),
                    (Err(w), Err(g)) => {
                        assert!(g.contains(w), "{raw:?} under {policy:?}: {g}");
                        assert!(g.contains("`f.k`"), "names the field: {g}");
                    }
                    _ => panic!("{raw:?} under {policy:?}: want {want:?}, got {got:?}"),
                }
            }
        }
    }

    #[test]
    fn a_driver_s_own_variable_is_taken_and_listed() {
        assert_eq!(kinds("r:${image_hashout}", &OWN), Ok(false));
        assert_eq!(kinds("${read://x:y}:${image_hashout}", &OWN), Ok(true));
        // A typo of it is refused, and the refusal lists what the field takes.
        let e = kinds("r:${hashout}", &OWN).expect_err("typo");
        assert!(e.contains("`${image_hashout}`"), "{e}");
        assert!(!e.contains("runtime_read"), "{e}");
        // Only as a bare name.
        assert!(kinds("${x:image_hashout}", &OWN).is_err());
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
