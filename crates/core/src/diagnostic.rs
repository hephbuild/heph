//! A user-facing diagnostic: the one error type that renderers *recognise*.
//!
//! An `anyhow` context chain says which code path raised an error. A
//! [`Diagnostic`] says what the user needs: what is wrong, at which stage,
//! where in their source, and what to do. A provider that evaluates its source
//! files, a spec parser, or a loaded plugin raises one. A renderer finds it
//! with the error walker ([`crate::hmemoizer::walk`]) and prints only that, so
//! the user sees none of the engine's boundary frames.
//!
//! Addresses are `String`s here, because `hcore` has no workspace dependencies.
//! `hplugin` re-exports these types and adds the typed frame of an engine
//! boundary (`StageFrame`).
//!
//! **Never hashed.** None of these types implements `Hash`, so a driver that
//! hashes its spec or its error cannot include one by accident. Nothing about a
//! diagnostic reaches a def hash, `hashin` or a cache key. The `compile_fail`
//! doctests that check this are in `hplugin::diagnostic`. This package is named
//! `core`, so a doctest here cannot name it as `hcore`, and would fail to
//! compile whatever these types derive.
//!
//! **Serialized** (`serde`) in the failure record ([`crate::failure`]), which
//! is in events and in the failure slot's `diagnostic.json`. Every field but
//! `stage` and `message` may be absent. A slot outlives the heph that wrote it,
//! so values from a newer heph must decode. An unknown stage reads as
//! [`Stage::Run`], and an unknown hint kind as [`HintKind::Other`]. A location
//! that [`SourceLoc::checked`] refuses, such as one with an absolute path, is
//! dropped, and the diagnostic around it is kept.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;
use std::fmt::Write as _;

/// The most bytes a message keeps. A longer one is cut at a char boundary and
/// marked with `…`.
pub const MESSAGE_CAP: usize = 2048;
/// The most hints a diagnostic keeps. When there are more, the last one kept is
/// a `+N more` hint that counts the rest.
pub const HINTS_CAP: usize = 8;
/// The most bytes one hint's text keeps.
pub const HINT_CAP: usize = 256;
/// The most lines a snippet keeps.
pub const SNIPPET_LINES_CAP: usize = 10;
/// The most chars one snippet line keeps.
pub const SNIPPET_LINE_CAP: usize = 200;
/// The most bytes a location's file keeps.
pub const FILE_CAP: usize = 1024;

/// Which stage of a build raised a failure. Serialized as its
/// [`as_str`](Stage::as_str) name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// A provider evaluated one of its source files (e.g. the buildfile
    /// provider's BUILD file, or a file it loads).
    Eval,
    /// A provider resolved a target's spec.
    Spec,
    /// A driver parsed a spec into a def.
    Parse,
    /// The engine linked a def's inputs and outputs, or hashed them.
    Link,
    /// A target ran.
    Run,
    /// A cache read or write.
    Cache,
    /// `.hephconfig`.
    Config,
    /// The command line.
    Cli,
}

impl Stage {
    /// The stage's name, as `--json` and the text renderers spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eval => "eval",
            Self::Spec => "spec",
            Self::Parse => "parse",
            Self::Link => "link",
            Self::Run => "run",
            Self::Cache => "cache",
            Self::Config => "config",
            Self::Cli => "cli",
        }
    }

    /// The stage named `s` by [`Stage::as_str`], or `None`.
    pub fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "eval" => Self::Eval,
            "spec" => Self::Spec,
            "parse" => Self::Parse,
            "link" => Self::Link,
            "run" => Self::Run,
            "cache" => Self::Cache,
            "config" => Self::Config,
            "cli" => Self::Cli,
            _ => return None,
        })
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where in the user's source a diagnostic points: a workspace-relative file
/// and, when the producer knows it, a position in it ([`LineCol`]). A location
/// with no position is for a file that failed as a whole.
///
/// `file` is never absolute and never leaves the workspace (`..`).
/// [`SourceLoc::checked`] and [`SourceLoc::file_only`] refuse such a path, and
/// a location from a loaded plugin is decoded through them.
///
/// Serialized flat, `{file, line, col, stale}`, with `line` and `col` null
/// for a location with no position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSourceLoc", into = "RawSourceLoc")]
pub struct SourceLoc {
    pub file: String,
    pub at: Option<LineCol>,
    /// The file changed after it was evaluated, so the text at `line:col` may
    /// not be what the diagnostic is about. The host sets this when it locates
    /// a declaration (`DeclAt::changed`). The plugin protocol does not carry
    /// it, so a location from a loaded plugin has false.
    pub stale: bool,
}

/// A position in a file: a 1-based line and a 1-based column. The column counts
/// chars, not bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCol {
    pub line: u32,
    pub col: u32,
}

/// A [`SourceLoc`] as written, and as decoded before [`SourceLoc::checked`]. It
/// has both a line and a column, or neither (the file alone). A record from an
/// older heph can lack `stale`, which then reads as false.
#[derive(Serialize, Deserialize)]
struct RawSourceLoc {
    file: String,
    line: Option<u32>,
    col: Option<u32>,
    #[serde(default)]
    stale: bool,
}

impl TryFrom<RawSourceLoc> for SourceLoc {
    type Error = String;

    fn try_from(raw: RawSourceLoc) -> Result<Self, String> {
        let loc = match (raw.line, raw.col) {
            (Some(line), Some(col)) => Self::checked(raw.file, line, col),
            (None, None) => Self::file_only(raw.file),
            _ => Err("the location has a line or a column, not both".to_owned()),
        }?;
        Ok(Self {
            stale: raw.stale,
            ..loc
        })
    }
}

impl From<SourceLoc> for RawSourceLoc {
    fn from(loc: SourceLoc) -> Self {
        Self {
            file: loc.file,
            line: loc.at.map(|at| at.line),
            col: loc.at.map(|at| at.col),
            stale: loc.stale,
        }
    }
}

/// Decodes [`Diagnostic::stage`]. An unknown name is [`Stage::Run`]. Only a
/// value that is not a string fails to decode.
fn lenient_stage<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Stage, D::Error> {
    let name = <std::borrow::Cow<'de, str>>::deserialize(d)?;
    Ok(Stage::from_name(&name).unwrap_or_else(|| {
        tracing::debug!(stage = %name, "unknown diagnostic stage read as `run`");
        Stage::Run
    }))
}

/// Decodes [`Diagnostic::location`]. A location of the wrong shape, or one that
/// [`SourceLoc::checked`] refuses, is `None`.
fn lenient_location<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<SourceLoc>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Loose {
        Loc(RawSourceLoc),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<Loose>::deserialize(d)? {
        Some(Loose::Loc(raw)) => SourceLoc::try_from(raw).ok(),
        Some(Loose::Other(_)) | None => None,
    })
}

impl SourceLoc {
    /// `file`, `line` and `col` as a location that is not stale. The error says
    /// why `file` is refused, for example because it is empty, is absolute, has
    /// a `..` or is over [`FILE_CAP`].
    pub fn checked(file: String, line: u32, col: u32) -> Result<Self, String> {
        Ok(Self {
            at: Some(LineCol { line, col }),
            ..Self::file_only(file)?
        })
    }

    /// `file` as a location with no position in it. Refuses the same files as
    /// [`SourceLoc::checked`].
    pub fn file_only(file: String) -> Result<Self, String> {
        Self::check_file(&file)?;
        Ok(Self {
            file,
            at: None,
            stale: false,
        })
    }

    /// Whether `file` may be the file of a location. The error says why not: see
    /// [`SourceLoc::checked`].
    pub fn check_file(file: &str) -> Result<(), String> {
        if file.is_empty() {
            return Err("the location's file is empty".to_owned());
        }
        if file.len() > FILE_CAP {
            return Err(format!("the location's file is over {FILE_CAP} bytes"));
        }
        if file.starts_with('/') || file.starts_with('\\') {
            return Err(format!(
                "the location's file {} is absolute, not workspace-relative",
                escape_control(file)
            ));
        }
        if file.split(['/', '\\']).any(|c| c == "..") {
            return Err(format!(
                "the location's file {} climbs out of the workspace",
                escape_control(file)
            ));
        }
        if file.chars().any(char::is_control) {
            return Err(format!(
                "the location's file {} holds a control character",
                escape_control(file)
            ));
        }
        Ok(())
    }
}

impl fmt::Display for SourceLoc {
    /// `file:line:col`, or `file` alone for a location with no position.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.file)?;
        match self.at {
            Some(LineCol { line, col }) => write!(f, ":{line}:{col}"),
            None => Ok(()),
        }
    }
}

/// A part of one source file: its start and end, each a 1-based line and a
/// 1-based column counted in chars. The end is exclusive, as the provider that
/// reported it measured it.
///
/// Do not use the span type of a parser instead, because those implement
/// `Hash`. Like every diagnostic type, this one does not, so it cannot reach a
/// def hash, a `hashin` or a cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

impl Span {
    /// Whether every line and column is 1-based (none is 0) and the end is
    /// not before the start.
    pub fn is_valid(&self) -> bool {
        self.start_line > 0
            && self.start_col > 0
            && self.end_line > 0
            && self.end_col > 0
            && (self.start_line, self.start_col) <= (self.end_line, self.end_col)
    }

    /// Where the span starts in `file`, as a location that is not stale.
    pub fn start_in(&self, file: &str) -> SourceLoc {
        SourceLoc {
            file: file.to_owned(),
            at: Some(LineCol {
                line: self.start_line,
                col: self.start_col,
            }),
            stale: false,
        }
    }
}

/// What a [`Hint`] offers. Serialized as its [`as_str`](HintKind::as_str)
/// name. An unknown name, from a newer heph, decodes as [`HintKind::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HintKind {
    /// A similar name: "did you mean `deps`?".
    DidYouMean,
    /// The values that would have been accepted.
    ValidValues,
    /// A tool the target uses but does not declare.
    DeclareTool,
    /// Where the full log is.
    SeeLog,
    /// How to make one source of a credential apply here. When none of the
    /// sources applies, there is one such hint per source, in chain order. Its
    /// text is also in the record's
    /// [`credential_walk`](crate::failure::FailureRecord::credential_walk).
    CredentialSource,
    /// Another live process uses the invocation ID: choose a new one, or stop
    /// that process.
    FreshInvocationId,
    /// No configured plugin provides the scheme of a configured remote cache:
    /// add the plugin that provides it to `plugins:`, or remove the cache.
    AddCachePlugin,
    /// Anything else.
    #[serde(other)]
    Other,
}

impl HintKind {
    /// The kind's name, as `--json` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DidYouMean => "did_you_mean",
            Self::ValidValues => "valid_values",
            Self::DeclareTool => "declare_tool",
            Self::SeeLog => "see_log",
            Self::CredentialSource => "credential_source",
            Self::FreshInvocationId => "fresh_invocation_id",
            Self::AddCachePlugin => "add_cache_plugin",
            Self::Other => "other",
        }
    }

    /// The kind named `s` by [`HintKind::as_str`]. An unknown name is
    /// [`HintKind::Other`].
    pub fn from_name(s: &str) -> Self {
        match s {
            "did_you_mean" => Self::DidYouMean,
            "valid_values" => Self::ValidValues,
            "declare_tool" => Self::DeclareTool,
            "see_log" => Self::SeeLog,
            "credential_source" => Self::CredentialSource,
            "fresh_invocation_id" => Self::FreshInvocationId,
            "add_cache_plugin" => Self::AddCachePlugin,
            _ => Self::Other,
        }
    }
}

/// One thing the user can do about a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hint {
    pub kind: HintKind,
    pub text: String,
}

impl Hint {
    pub fn new(kind: HintKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// A failure in the user's words: one sentence of what is wrong, where, and
/// what to do. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// A stage that this heph does not know, for example in the
    /// `diagnostic.json` of a newer heph, decodes as [`Stage::Run`].
    #[serde(deserialize_with = "lenient_stage")]
    pub stage: Stage,
    /// The target it is about (`//pkg:name`); `None` for a file culprit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// One sentence, in the user's words.
    pub message: String,
    /// A location that [`SourceLoc::checked`] refuses, or one of the wrong
    /// shape, decodes as `None`, and the rest of the diagnostic is kept.
    #[serde(
        default,
        deserialize_with = "lenient_location",
        skip_serializing_if = "Option::is_none"
    )]
    pub location: Option<SourceLoc>,
    /// Source lines around `location`, as the producer laid them out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<Hint>,
    /// Which plugin or driver raised it. For a plugin's diagnostic, the host
    /// sets this and ignores what the plugin says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// A cap cut something ([`Diagnostic::bounded`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// This diagnostic says everything that the error under it on the chain
    /// says. This is so when heph rewords a typed error, such as an unknown
    /// option or a driver not found. A reader must not show the frames under it
    /// as causes, because that would say the same thing twice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restates_source: bool,
}

impl Diagnostic {
    pub fn new(stage: Stage, message: impl Into<String>) -> Self {
        Self {
            stage,
            addr: None,
            message: message.into(),
            location: None,
            snippet: None,
            hints: Vec::new(),
            plugin: None,
            truncated: false,
            restates_source: false,
        }
    }

    pub fn with_addr(mut self, addr: impl Into<String>) -> Self {
        self.addr = Some(addr.into());
        self
    }

    pub fn with_location(mut self, location: SourceLoc) -> Self {
        self.location = Some(location);
        self
    }

    pub fn with_snippet(mut self, snippet: impl Into<String>) -> Self {
        self.snippet = Some(snippet.into());
        self
    }

    pub fn with_hint(mut self, hint: Hint) -> Self {
        self.hints.push(hint);
        self
    }

    pub fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        self.plugin = Some(plugin.into());
        self
    }

    /// `self` within the caps, with control characters escaped. The host keeps
    /// this form of a diagnostic that a loaded plugin raised. Any cut sets
    /// [`Diagnostic::truncated`].
    pub fn bounded(mut self) -> Self {
        let mut cut = false;
        self.message = bound_text(&self.message, MESSAGE_CAP, &mut cut);
        if let Some(addr) = &mut self.addr {
            *addr = bound_text(addr, FILE_CAP, &mut cut);
        }
        if let Some(plugin) = &mut self.plugin {
            *plugin = bound_text(plugin, HINT_CAP, &mut cut);
        }
        if self.hints.len() > HINTS_CAP {
            let more = self.hints.len() - (HINTS_CAP - 1);
            self.hints.truncate(HINTS_CAP - 1);
            self.hints
                .push(Hint::new(HintKind::Other, format!("+{more} more")));
            cut = true;
        }
        for hint in &mut self.hints {
            hint.text = bound_text(&hint.text, HINT_CAP, &mut cut);
        }
        if let Some(snippet) = &mut self.snippet {
            *snippet = bound_snippet(snippet, &mut cut);
        }
        self.truncated |= cut;
        self
    }
}

impl fmt::Display for Diagnostic {
    /// `file:line:col: message`, or the message alone without a location. A
    /// `{:#}` log line shows this text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(loc) = &self.location {
            write!(f, "{loc}: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for Diagnostic {}

/// `s` with control characters escaped, cut to `cap` bytes at a char boundary.
/// A cut text ends with `…`, which counts toward `cap`. Sets `cut` when it cuts.
pub fn bound_text(s: &str, cap: usize, cut: &mut bool) -> String {
    let escaped = escape_control(s);
    if escaped.len() <= cap {
        return escaped.into_owned();
    }
    *cut = true;
    let mut end = cap.saturating_sub('…'.len_utf8());
    while !escaped.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(escaped.get(..end).unwrap_or_default());
    out.push('…');
    out
}

/// `s` on one line: each of its lines trimmed, the blank ones dropped, the
/// rest joined with one space. The causes in a record have this form, and so do
/// the messages of `run --json` and `inspect failure`.
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for line in s.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// At most [`SNIPPET_LINES_CAP`] lines of `s`, each cut by [`bound_line`]. When
/// lines are left out, a `…` line follows the last one kept. Sets `cut` when it
/// cuts anything.
pub fn bound_snippet(s: &str, cut: &mut bool) -> String {
    let mut out = String::new();
    for (i, line) in s.lines().enumerate() {
        if i == SNIPPET_LINES_CAP {
            *cut = true;
            out.push_str("\n…");
            break;
        }
        if i > 0 {
            out.push('\n');
        }
        push_bounded_line(&mut out, line, cut);
    }
    out
}

/// One snippet line: at most [`SNIPPET_LINE_CAP`] chars, with control
/// characters escaped. A cut line ends with `…`. Sets `cut` when it cuts.
pub fn bound_line(line: &str, cut: &mut bool) -> String {
    let mut out = String::new();
    push_bounded_line(&mut out, line, cut);
    out
}

fn push_bounded_line(out: &mut String, line: &str, cut: &mut bool) {
    let line = escape_control(line);
    match line.char_indices().nth(SNIPPET_LINE_CAP) {
        None => out.push_str(&line),
        Some(_) => {
            *cut = true;
            let end = line
                .char_indices()
                .nth(SNIPPET_LINE_CAP - 1)
                .map_or(line.len(), |(at, _)| at);
            out.push_str(line.get(..end).unwrap_or_default());
            out.push('…');
        }
    }
}

/// Whether a terminal could act on `c`, or `c` is invisible and changes how the
/// text around it is drawn:
/// - the control characters `C0` (except tab and newline), DEL and `C1`;
/// - a bidi embedding, override or isolate (U+202A–U+202E, U+2066–U+2069). The
///   terminal would draw the text after it in another order: U+202E shows
///   `exe.txt` for `txt.exe`;
/// - a direction mark (U+200E, U+200F, U+061C);
/// - the line and paragraph separators (U+2028, U+2029);
/// - the zero-width no-break space (U+FEFF).
///
/// All code that escapes untrusted text must use this set: [`escape_control`]
/// (messages, source excerpts), the escaper of log tails, and session replay.
pub fn is_terminal_control(c: char) -> bool {
    matches!(
        c,
        '\0'..='\x08'
            | '\x0b'..='\x1f'
            | '\x7f'..='\u{9f}'
            | '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// `s` with every [`is_terminal_control`] character written as an escape
/// (`\x1b`, `\u{85}`, `\u{202e}`). Text on a terminal then never moves the
/// cursor, changes the colors or appears in another order. Keeps `\n` and `\t`.
/// Borrowed when there is nothing to escape.
pub fn escape_control(s: &str) -> Cow<'_, str> {
    if !s.chars().any(is_terminal_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if !is_terminal_control(c) {
            out.push(c);
        } else if c.is_ascii() {
            // Writing to a `String` cannot fail.
            write!(out, "\\x{:02x}", u32::from(c)).unwrap_or_default();
        } else {
            write!(out, "\\u{{{:x}}}", u32::from(c)).unwrap_or_default();
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_control_escapes_csi_and_c1_but_keeps_newlines() {
        assert_eq!(escape_control("a\x1b[2Jb"), "a\\x1b[2Jb");
        assert_eq!(escape_control("a\u{85}b"), "a\\u{85}b");
        assert_eq!(escape_control("a\r\nb\tc\x7f"), "a\\x0d\nb\tc\\x7f");
        assert!(matches!(escape_control("plain é"), Cow::Borrowed(_)));
    }

    #[test]
    fn one_line_joins_trimmed_lines() {
        assert_eq!(
            one_line("2 errors:\n  [0] a\r\n\n  [1] b  "),
            "2 errors: [0] a [1] b"
        );
        assert_eq!(one_line("plain"), "plain");
        assert_eq!(one_line(" \n\t\n"), "");
    }

    /// The format characters that reorder or hide text are escaped in messages
    /// and source excerpts, as in log tails. The characters next to them (the
    /// zero-width joiners, U+202F, U+2065) are not.
    #[test]
    fn escape_control_escapes_every_format_character() {
        let escaped = [
            '\u{61c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202b}',
            '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
            '\u{feff}',
        ];
        for c in escaped {
            let want = format!("txt\\u{{{:x}}}exe", u32::from(c));
            assert_eq!(escape_control(&format!("txt{c}exe")), want, "{c:?}");
        }
        for c in ['\u{200c}', '\u{200d}', '\u{202f}', '\u{2065}', '\u{61b}'] {
            let s = format!("a{c}b");
            assert!(matches!(escape_control(&s), Cow::Borrowed(_)), "{c:?}");
        }
    }

    #[test]
    fn bounded_caps_each_field_and_marks_the_cut() {
        let d = Diagnostic {
            hints: (0..20)
                .map(|i| Hint::new(HintKind::Other, format!("h{i}")))
                .collect(),
            snippet: Some((0..30).map(|i| format!("line {i}\n")).collect()),
            ..Diagnostic::new(Stage::Run, "é".repeat(MESSAGE_CAP))
        }
        .bounded();
        assert!(d.truncated);
        assert!(d.message.len() <= MESSAGE_CAP, "{}", d.message.len());
        assert!(d.message.ends_with('…'));
        assert_eq!(d.hints.len(), HINTS_CAP);
        assert_eq!(d.hints.last().map(|h| h.text.as_str()), Some("+13 more"));
        assert_eq!(
            d.snippet.as_deref().map(|s| s.lines().count()),
            Some(SNIPPET_LINES_CAP + 1)
        );

        // The text of a hint is cut at HINT_CAP bytes. A snippet line is cut at
        // SNIPPET_LINE_CAP chars, and the lines around it are kept whole.
        let long = format!("{}\nshort", "é".repeat(3 * SNIPPET_LINE_CAP));
        let d = Diagnostic {
            hints: vec![Hint::new(HintKind::Other, "h".repeat(3 * HINT_CAP))],
            snippet: Some(long),
            ..Diagnostic::new(Stage::Run, "m")
        }
        .bounded();
        assert!(d.truncated);
        let hint = d.hints.first().map(|h| h.text.as_str()).unwrap_or_default();
        assert!(hint.len() <= HINT_CAP, "{} bytes", hint.len());
        assert!(hint.ends_with('…'));
        let snippet = d.snippet.as_deref().unwrap_or_default();
        let lines: Vec<&str> = snippet.lines().collect();
        assert_eq!(lines.len(), 2, "{snippet}");
        let first = lines.first().copied().unwrap_or_default();
        assert_eq!(first.chars().count(), SNIPPET_LINE_CAP);
        assert!(first.ends_with('…'));
        assert_eq!(lines.get(1).copied(), Some("short"));
    }

    /// A snippet line within [`SNIPPET_LINE_CAP`] chars is kept whole, however
    /// many bytes its chars use. A line with one char more is cut.
    #[test]
    fn bound_snippet_cuts_a_line_by_chars() {
        let mut cut = false;
        let at_cap = "é".repeat(SNIPPET_LINE_CAP);
        assert_eq!(bound_snippet(&at_cap, &mut cut), at_cap);
        assert!(!cut);
        let over = "é".repeat(SNIPPET_LINE_CAP + 1);
        let out = bound_snippet(&over, &mut cut);
        assert!(cut);
        assert_eq!(out.chars().count(), SNIPPET_LINE_CAP);
        assert_eq!(out, format!("{}…", "é".repeat(SNIPPET_LINE_CAP - 1)));
    }

    #[test]
    fn bounded_leaves_a_small_diagnostic_alone() {
        let d =
            Diagnostic::new(Stage::Eval, "bad").with_hint(Hint::new(HintKind::DidYouMean, "deps"));
        assert_eq!(d.clone().bounded(), d);
    }

    #[test]
    fn source_loc_refuses_absolute_dotdot_and_control() {
        assert!(SourceLoc::checked("p/BUILD".into(), 1, 1).is_ok());
        assert!(SourceLoc::checked("p/..x/BUILD".into(), 1, 1).is_ok());
        for bad in [
            "/etc/passwd",
            "../x",
            "p/../../x",
            "p\\..\\x",
            "",
            "p/\x1b[2J",
        ] {
            assert!(SourceLoc::checked(bad.into(), 1, 1).is_err(), "{bad:?}");
            assert!(SourceLoc::file_only(bad.into()).is_err(), "{bad:?}");
        }
    }

    /// `stale` survives a round trip, and a location without the field decodes
    /// as not stale. A stale location is still refused when its file is not
    /// allowed.
    #[test]
    fn source_loc_stale_round_trips_and_defaults_to_false() {
        let mut loc = SourceLoc::checked("p/BUILD".into(), 4, 5).expect("loc");
        loc.stale = true;
        let json = serde_json::to_value(&loc).expect("encode");
        assert_eq!(
            json,
            serde_json::json!({"file": "p/BUILD", "line": 4, "col": 5, "stale": true})
        );
        assert_eq!(
            serde_json::from_value::<SourceLoc>(json).expect("decode"),
            loc
        );
        let old: SourceLoc =
            serde_json::from_value(serde_json::json!({"file": "p/BUILD", "line": 4, "col": 5}))
                .expect("decode a location without stale");
        assert!(!old.stale);
        assert!(
            serde_json::from_value::<SourceLoc>(
                serde_json::json!({"file": "/etc/passwd", "line": 1, "col": 1, "stale": true})
            )
            .is_err()
        );
    }

    /// The name of every stage, as `--json` writes it. `as_str`, `Display` and
    /// `from_name` agree on it, and `from_name` reads only the names that
    /// `as_str` writes. Because of the `match`, a new stage does not compile
    /// here until it has a row.
    #[test]
    fn every_stage_spelling() {
        const ROWS: [(Stage, &str); 8] = [
            (Stage::Eval, "eval"),
            (Stage::Spec, "spec"),
            (Stage::Parse, "parse"),
            (Stage::Link, "link"),
            (Stage::Run, "run"),
            (Stage::Cache, "cache"),
            (Stage::Config, "config"),
            (Stage::Cli, "cli"),
        ];
        for (stage, name) in ROWS {
            match stage {
                Stage::Eval
                | Stage::Spec
                | Stage::Parse
                | Stage::Link
                | Stage::Run
                | Stage::Cache
                | Stage::Config
                | Stage::Cli => {}
            }
            assert_eq!(stage.as_str(), name);
            assert_eq!(stage.to_string(), name);
            assert_eq!(Stage::from_name(name), Some(stage), "{name}");
        }
        for near in ["", "Eval", "EVAL", " eval", "eval ", "evaluate", "runs"] {
            assert_eq!(Stage::from_name(near), None, "{near:?}");
        }
    }

    /// The name of every hint kind, tested as [`every_stage_spelling`] tests the
    /// stages. A name that no kind writes reads as `Other`.
    #[test]
    fn every_hint_kind_spelling() {
        const ROWS: [(HintKind, &str); 8] = [
            (HintKind::DidYouMean, "did_you_mean"),
            (HintKind::ValidValues, "valid_values"),
            (HintKind::DeclareTool, "declare_tool"),
            (HintKind::SeeLog, "see_log"),
            (HintKind::CredentialSource, "credential_source"),
            (HintKind::FreshInvocationId, "fresh_invocation_id"),
            (HintKind::AddCachePlugin, "add_cache_plugin"),
            (HintKind::Other, "other"),
        ];
        for (kind, name) in ROWS {
            match kind {
                HintKind::DidYouMean
                | HintKind::ValidValues
                | HintKind::DeclareTool
                | HintKind::SeeLog
                | HintKind::CredentialSource
                | HintKind::FreshInvocationId
                | HintKind::AddCachePlugin
                | HintKind::Other => {}
            }
            assert_eq!(kind.as_str(), name);
            assert_eq!(HintKind::from_name(name), kind, "{name}");
        }
        for unknown in [
            "",
            "DidYouMean",
            "did-you-mean",
            "see_logs",
            "from_the_future",
        ] {
            assert_eq!(HintKind::from_name(unknown), HintKind::Other, "{unknown:?}");
        }
    }

    #[test]
    fn display_is_location_then_message() {
        let d = Diagnostic::new(Stage::Eval, "unknown option `dep`")
            .with_location(SourceLoc::checked("p/BUILD".into(), 4, 5).expect("loc"));
        assert_eq!(d.to_string(), "p/BUILD:4:5: unknown option `dep`");
        let d = Diagnostic::new(Stage::Eval, "evaluation failed")
            .with_location(SourceLoc::file_only("p/BUILD".into()).expect("loc"));
        assert_eq!(d.to_string(), "p/BUILD: evaluation failed");
    }
}
