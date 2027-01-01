//! One failure, drawn from its [`FailureRecord`]: the box every text
//! renderer prints (the report after the TUI, the line backend's live block,
//! the CI end-of-run box), and the facts `--json` adds from the same record.
//! It is written once here, so no two renderers can say a failure differently.
//!
//! ```text
//! ✗ //p:t · exit status 1
//!   unknown option `dep` for driver exec
//!     ╭─[p/BUILD:4:5]
//!   4 │     dep = [],
//!     │     ─┬─
//!     │      ╰── did you mean `deps`?
//!     ╰────
//!   valid options: deps, tools
//!   reached by: //a:root → //p:t
//!      ╭─[log · 12 lines]
//!      │ … 10 earlier lines
//!   11 │ compiling
//!   12 │ error: boom
//!      ╰────
//!   log: heph log //p:t
//! ```
//!
//! The code is pure except for two bounded reads of files the record names:
//! - the source file a location points into. The excerpt is framed again from
//!   the file as it is on disk, never from the producer's layout;
//! - the failure slot's log, through [`hcore::failure_log::open_tail`], which
//!   says whether the log is still this failure's.
//!
//! Every text heph wrote (the message, a cause, a hint, a location) goes
//! through [`message`]: heph's home redacted, workspace paths relative,
//! controls escaped. A log line keeps its paths and goes through
//! [`escape_log_tail`]; heph's home is still redacted from it.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crossterm::style::Stylize;
use hcore::diagnostic::{Hint, HintKind, SNIPPET_LINE_CAP, SNIPPET_LINES_CAP, SourceLoc, Stage};
use hcore::events::{FailedIn, FailureRecord, LogRef};
use hcore::failure::{CredentialWalkData, DiffLine, DiffOp, FrozenDiff};
use hcore::failure_log::{self, TAIL_LINES_CAP, TAIL_MAX_BYTES, TailRead};
use serde::Serialize;
use unicode_width::UnicodeWidthChar;

use crate::tui::failure_rows::{
    LogRow, TailRows, fixes_rows, kept_outputs, left_behind_rows_in, log_line_count, log_readable,
    network_row, reached_by_rows, shell_quote, tail_rows, took_down_row,
};
use crate::tui::text::{
    ELLIPSIS, Redact, TAB_STOP, WorkspaceRel, clean_inline, cut_right, escape_control,
    escape_log_tail, expand_tabs, message, sgr_len, width,
};

/// The report draws at most this many failures as full boxes. Each further
/// failure gets one line.
pub const BOX_CAP: usize = 50;

/// How many culprits the totals line names before `+N more`.
pub const TOTALS_NAMED: usize = 5;

/// The widest a culprit's name gets on the totals line, in columns.
pub const TOTALS_NAME_MAX: usize = 120;

/// The largest source file an excerpt is read from. A hand-written source
/// file is far smaller. The location in a larger file is named without an
/// excerpt.
const SOURCE_READ_CAP: u64 = 4 * 1024 * 1024;

/// Which screen a box is drawn for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RenderMode {
    /// As the failure happens or at the end of a run without the TUI: the
    /// line backend's live block and the CI box. Paths into heph's home
    /// (the slot's log, its `out/`) are named, for a CI log to point at.
    #[default]
    Line,
    /// The report after the TUI is torn down. It shows no path into heph's
    /// home: the log and the kept outputs are named by the command that
    /// reads them.
    Report,
}

/// What a box is drawn with, beyond its record. Build it before the render:
/// [`WorkspaceRel::workspace`] and [`Redact::heph_home`] read the filesystem.
#[derive(Debug, Clone)]
pub struct RenderCtx {
    /// The workspace, which heph's text names paths relative to.
    pub rel: WorkspaceRel,
    /// heph's home, which no text shows.
    pub redact: Redact,
    /// Where a location's file is read from to frame its excerpt; `None`
    /// names the location without one.
    pub source_root: Option<PathBuf>,
    /// The columns rows wrap at, read when the box is drawn: the report
    /// wraps at the width the terminal has after teardown. `None` never
    /// wraps, for a CI log.
    pub width: Option<usize>,
    /// Paint the box, and keep the log's own SGR colours.
    pub color: bool,
    /// The most log lines a box shows, within [`TAIL_LINES_CAP`].
    pub log_lines: usize,
    pub mode: RenderMode,
}

impl Default for RenderCtx {
    fn default() -> Self {
        Self {
            rel: WorkspaceRel::default(),
            redact: Redact::default(),
            source_root: None,
            width: None,
            color: false,
            log_lines: TAIL_LINES_CAP,
            mode: RenderMode::default(),
        }
    }
}

/// The facts `run --json` (contract 2) adds to a failure's entry, from the
/// same record the boxes are drawn from. Every field is written, `location`
/// as `null` when there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Contract2Fields {
    pub stage: Stage,
    pub location: Option<SourceLoc>,
    pub hints: Vec<Hint>,
    /// A cap cut something from the record.
    pub truncated: bool,
    /// A newer failed run filled the failure slot after this failure, so the
    /// slot's log is not this failure's.
    pub log_replaced: bool,
    /// The run's output reached a terminal while it ran.
    pub streamed: bool,
    /// The engine boundary the failure crossed innermost
    /// ([`FailureRecord::boundary`]).
    pub boundary: Option<String>,
    /// No source of a credential it needed applies here: the walk
    /// ([`FailureRecord::credential_walk`]).
    pub credential_walk: Option<CredentialWalkData>,
}

/// `rec`'s [`Contract2Fields`]. Reads the slot's manifest, as the box does,
/// to tell whether its log was replaced.
pub fn json_facts(rec: &FailureRecord) -> Contract2Fields {
    let d = &rec.diagnostic;
    Contract2Fields {
        stage: d.stage,
        location: d.location.clone(),
        hints: d.hints.clone(),
        truncated: d.truncated,
        log_replaced: rec.log.as_ref().is_some_and(|log| {
            log.memory_tail.is_none()
                && matches!(failure_log::open_tail(log, 0, 0), TailRead::Replaced)
        }),
        streamed: rec.streamed,
        boundary: rec.boundary.clone(),
        credential_walk: rec.credential_walk.clone(),
    }
}

/// What a box names a failure by: its target, or the file that did not
/// evaluate.
fn culprit_name<'a>(rec: &'a FailureRecord, ctx: &RenderCtx) -> Cow<'a, str> {
    match (&rec.addr, &rec.file) {
        (Some(addr), _) => clean_inline(addr),
        (None, Some(file)) => message(file, &ctx.redact, &ctx.rel),
        (None, None) => clean_inline(&rec.entry),
    }
}

/// The address `heph log` reads the failure's log by.
fn log_addr(rec: &FailureRecord) -> &str {
    rec.addr.as_deref().unwrap_or(&rec.entry)
}

/// The row of a log whose slot is gone. The slot is cleared when the
/// target next resolves, and by `heph tool gc` or a clean
/// (`docs/FAILURE_OUTPUTS.md`); no command reads it back.
const LOG_CLEARED: &str = "log cleared (a later run, gc or clean removed it); re-run to regenerate";

/// Why no log was kept, when the record says. A run whose outputs are
/// credential material keeps its log in memory only, and its tail is all the
/// box has. The words are those of the `sandbox:` row for the same fact:
/// `(credential material)`.
fn none_kept_why(rec: &FailureRecord) -> Option<&'static str> {
    rec.log
        .as_ref()
        .filter(|l| l.path.is_none() && l.memory_tail.is_some())
        .map(|_| "credential material")
}

/// How the run ended, for the header: its timeout, its exit, or a
/// `--frozen` difference. `None` when the message says what went wrong.
fn status(rec: &FailureRecord) -> Option<String> {
    if let Some(end) = rec.process_end() {
        return Some(match clean_inline(&end) {
            Cow::Borrowed(_) => end,
            Cow::Owned(cleaned) => cleaned,
        });
    }
    rec.frozen_diff
        .as_ref()
        .map(|_| "generated output differs from tree".to_owned())
}

/// Whether the header's [`status`] says the message, so that a renderer
/// leaves it out. That is so in two cases: compact replaced the message with
/// how the process ended ([`FailureRecord::message_is_status`]), or it is
/// the message of a `--frozen` check, whose diff the box draws. A driver's
/// own diagnostic beside an exit is shown.
fn message_in_header(rec: &FailureRecord) -> bool {
    match rec.process_end() {
        Some(_) => rec.message_is_status(),
        None => rec.frozen_diff.is_some(),
    }
}

/// The message a renderer shows under its header, or `None` when the
/// header's status says all of it ([`message_in_header`]).
///
/// A message can hold a wrapper's words and the status the header carries
/// (`<remedy>: exit status 1`). Then only the wrapper's words are shown
/// ([`FailureRecord::message_beside_status`]). The record carries them
/// apart, so nothing is cut from the message's text. The record, and so
/// `--json`'s `error`, keeps the whole message.
fn shown_message(rec: &FailureRecord) -> Option<&str> {
    if message_in_header(rec) {
        return None;
    }
    Some(rec.message_beside_status())
}

/// A hint as a row: a near-miss name as the question it answers, any other
/// kind as its own sentence.
pub fn hint_text(h: &Hint, ctx: &RenderCtx) -> String {
    let text = message(&h.text, &ctx.redact, &ctx.rel);
    match h.kind {
        HintKind::DidYouMean => format!("did you mean `{text}`?"),
        _ => text.into_owned(),
    }
}

/// A credential walk's rows, one per source in chain order:
/// `1. env(TOKEN): TOKEN unset → set TOKEN in this environment`, then
/// `+N more sources` for those the record left out.
fn walk_rows(walk: &CredentialWalkData, ctx: &RenderCtx) -> Vec<String> {
    let text = |s: &str| message(s, &ctx.redact, &ctx.rel).into_owned();
    let mut rows: Vec<String> = walk
        .sources
        .iter()
        .map(|s| {
            let n = u64::from(s.index).saturating_add(1);
            match &s.skipped {
                Some(why) => format!(
                    "{n}. {}: {} → {}",
                    text(&s.source),
                    text(why),
                    text(&s.hint)
                ),
                None => format!("{n}. {}: applies", text(&s.source)),
            }
        })
        .collect();
    if walk.more > 0 {
        rows.push(format!("+{} more sources", walk.more));
    }
    rows
}

/// The rows under a box's header that say what failed, in this order:
/// - the message's lines, left out when the header's status says it;
/// - its causes, one `- ` row each, then `+N more`;
/// - an abandoned run's row;
/// - a credential's walk.
fn message_rows(rec: &FailureRecord, ctx: &RenderCtx) -> Vec<String> {
    let mut rows = Vec::new();
    if let Some(shown) = shown_message(rec) {
        let msg = message(shown, &ctx.redact, &ctx.rel);
        rows.extend(msg.lines().map(str::to_owned));
    }
    for cause in &rec.causes {
        rows.push(format!("- {}", message(cause, &ctx.redact, &ctx.rel)));
    }
    if rec.more_causes > 0 {
        rows.push(format!("+{} more", rec.more_causes));
    }
    if rec.timed_out.as_ref().is_some_and(|t| t.abandoned) {
        rows.push(hcore::failure::ABANDONED.to_owned());
    }
    if let Some(walk) = &rec.credential_walk {
        rows.extend(walk_rows(walk, ctx));
    }
    rows
}

/// What the incomplete-selection block shows for one skipped scope, from the
/// record a box would draw for it, one row each:
/// - the header's status, when there is one;
/// - the box's [`message_rows`];
/// - `in <culprit>`, when the failure is not the scope's `own`, unless the
///   location below names the culprit's own file;
/// - the location as `at <file>:<line>:<col>`;
/// - every hint.
///
/// The error's chain is never shown: the block's first column names the
/// scope, and the record's message is what went wrong.
pub fn gap_rows(rec: &FailureRecord, own: bool, ctx: &RenderCtx) -> Vec<String> {
    let mut rows: Vec<String> = status(rec).into_iter().collect();
    rows.extend(message_rows(rec, ctx));
    let d = &rec.diagnostic;
    let located_in_culprit = rec.file.is_some() && rec.location_is_culprit_file;
    if !own && !located_in_culprit && (rec.addr.is_some() || rec.file.is_some()) {
        rows.push(format!("in {}", culprit_name(rec, ctx)));
    }
    if let Some(loc) = &d.location {
        rows.push(format!(
            "at {}",
            message(&loc.to_string(), &ctx.redact, &ctx.rel)
        ));
    }
    rows.extend(d.hints.iter().map(|h| hint_text(h, ctx)));
    rows
}

/// The [`network_row`] of `rec`.
fn network(rec: &FailureRecord) -> Option<String> {
    let network = rec.network.as_ref()?;
    network_row(log_addr(rec), &network.state)
}

/// One failure's box, ending in a newline. See the module docs for the
/// layout:
/// 1. the header, `✗ //t · exit status 1` (or `✗ d/BUILD`);
/// 2. the message, wrapped. It is left out when the header's status says it:
///    a process's exit or timeout with no diagnostic of its driver's, or a
///    diff. Then its causes, outermost first, one `- ` row each: an
///    aggregate's members, or the frames under a diagnostic (for a plugin's
///    host-callback failure, the host's words). Then a credential's walk,
///    one row per source with its hint ([`walk_rows`]);
/// 3. the location's excerpt (`╭─[p/BUILD:4:5]`) with a marker under the
///    span, the near-miss hint at its end; `at p/BUILD:4` when the file
///    cannot frame it;
/// 4. the other hints, then a `--frozen` diff;
/// 5. `reached by:`;
/// 6. the log, as [`tail_rows`] decides, or why it is not this failure's;
/// 7. what the command got of this machine's added CAs ([`network_row`]);
/// 8. what the run left behind, with what failed after the exit in rows of
///    its own, because the message never says it.
pub fn render_box(rec: &FailureRecord, ctx: &RenderCtx) -> String {
    let mut b = BoxWriter::new(ctx);
    let d = &rec.diagnostic;
    let status = status(rec);
    b.header(&culprit_name(rec, ctx), status.as_deref());

    for row in message_rows(rec, ctx) {
        b.row(&row);
    }

    let mut attached = None;
    if let Some(loc) = &d.location {
        let near_miss = d.hints.iter().position(|h| h.kind == HintKind::DidYouMean);
        let label = near_miss
            .and_then(|i| d.hints.get(i))
            .map(|h| hint_text(h, ctx));
        let source = ctx
            .source_root
            .as_deref()
            .filter(|_| loc.at.is_some())
            .and_then(|r| read_source(r, loc));
        match reframe(
            source.as_deref(),
            d.snippet.as_deref(),
            loc,
            label.as_deref(),
        ) {
            Some(rows) => {
                b.excerpt(&message(&loc.to_string(), &ctx.redact, &ctx.rel), &rows);
                attached = near_miss;
            }
            None => {
                let file = message(&loc.file, &ctx.redact, &ctx.rel);
                match loc.at {
                    Some(at) => b.row(&format!("at {file}:{}", at.line)),
                    // The file alone: the header already names a file
                    // culprit's own file, so only another file is a row.
                    None if !rec.location_is_culprit_file => {
                        b.row(&format!("at {file}"));
                    }
                    None => {}
                }
            }
        }
    }
    // A credential source's hint is drawn on its source's row.
    let walk_drawn = rec.credential_walk.is_some();
    for (i, h) in d.hints.iter().enumerate() {
        if Some(i) != attached && !(walk_drawn && h.kind == HintKind::CredentialSource) {
            b.row(&hint_text(h, ctx));
        }
    }
    if let Some(diff) = &rec.frozen_diff {
        b.diff(diff);
    }
    for row in reached_by_rows(&rec.path, rec.file.is_some()) {
        b.row(&row);
    }
    if let Some(row) = rec.took_down.as_ref().and_then(took_down_row) {
        b.row(&row);
    }
    if let Some(log) = &rec.log {
        b.log(rec, log);
    }
    if let Some(row) = network(rec) {
        b.row(&row);
    }
    if let Some(left) = &rec.left_behind {
        // A failure before the run never had a log: no `log:` row, not even
        // `none kept`.
        let log_row = if rec.log.is_some() || rec.failed_in != FailedIn::BeforeRun {
            LogRow::Show(none_kept_why(rec))
        } else {
            LogRow::Omit
        };
        // What failed after the exit is said once: never in the message,
        // always in rows of its own.
        b.out.push_str(&left_behind_rows_in(
            log_addr(rec),
            left,
            ctx.mode == RenderMode::Line,
            log_row,
            |s| message(s, &ctx.redact, &ctx.rel).into_owned(),
        ));
    }
    b.out
}

/// What every renderer prints for one failure, ending in a newline: its box
/// ([`render_box`]), or, for a failure its streamed line already told
/// ([`FailureRecord::told_streamed`]), only the lines naming what failed
/// after the exit ([`after_exit_lines`]). Empty when the streamed line
/// said it all ([`FailureRecord::told_in_full`]).
pub fn render_failure(rec: &FailureRecord, ctx: &RenderCtx) -> String {
    if rec.told_streamed() {
        after_exit_lines(rec, ctx)
    } else {
        render_box(rec, ctx)
    }
}

/// What failed after a streamed failure's exit. The streamed line was
/// printed before that, so it cannot say it. One line each,
/// `✗ //t · <what>: <why>`, the header in the streamed line's red bold, each
/// ending in a newline. The exec failure is not told again, nor its log.
/// - `failure_out not kept: <why>`, when keeping the matches failed,
///   then that this run's matches are lost and where its log is;
/// - the `in_place` write-back on failure: `fixes written, …:` with the
///   paths and the restore under it, as the box words them; or `fixes not
///   written: <reason>`, with the refusal under it; or, when the write
///   failed, `fixes not written: the write failed: <its error>`;
/// - then what it kept: `sandbox: <what became of it>`,
///   the box's `sandbox:` row; `kept: <groups> · <where>`, the box's
///   `outputs:` row ([`kept_outputs`]): the slot's `out/` in
///   [`RenderMode::Line`], the command that lists them otherwise.
///
/// A text's further lines follow its first, two spaces in. Every text is
/// worded as the box words it (home redacted, workspace paths relative,
/// control bytes escaped). Empty for any failure that is not
/// [`FailureRecord::told_after_exit`].
pub fn after_exit_lines(rec: &FailureRecord, ctx: &RenderCtx) -> String {
    let mut out = String::new();
    let Some(left) = rec.left_behind.as_ref().filter(|_| rec.told_after_exit()) else {
        return out;
    };
    let head = paint(
        &format!("✗ {}", culprit_name(rec, ctx)),
        Tone::RedBold,
        ctx.color,
    );
    // `<head> · <what><text's first line>`, then its other lines indented.
    // Two spaces, where the box indents by four: these lines have no box
    // rule to clear. They hang off a `✗ //t` header, and two columns is the
    // width of its `✗ `, so a further line starts under the culprit's name.
    // A fact's frames are joined only here, to print them.
    let told = |out: &mut String, what: &str, frames: &[String]| {
        let text = hcore::events::JoinedFrames(frames).to_string();
        let text = message(&text, &ctx.redact, &ctx.rel);
        let mut lines = text.lines();
        out.push_str(&head);
        out.push_str(" · ");
        out.push_str(what);
        out.push_str(lines.next().unwrap_or_default());
        out.push('\n');
        for l in lines {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
        }
    };
    if !left.outputs_not_kept.is_empty() {
        told(&mut out, "failure_out not kept: ", &left.outputs_not_kept);
        out.push_str("  this run's failure_out is lost; its log: heph log ");
        out.push_str(&shell_quote(log_addr(rec)));
        out.push('\n');
    }
    match &left.fixes {
        None => {}
        // The write's error says why on the line itself. It is matched on
        // the typed cause, never on the reason's words. An older record has
        // no typed cause and gets the generic row below.
        Some(hcore::events::FixesData::NotWritten {
            detail,
            cause: Some(hcore::events::NotWrittenCause::WriteFailed),
            ..
        }) if !detail.is_empty() => {
            told(&mut out, "fixes not written: the write failed: ", detail);
        }
        Some(fixes) => {
            let mut rows = String::new();
            let inspect = (ctx.mode != RenderMode::Line).then(|| log_addr(rec));
            fixes_rows(&mut rows, "", fixes, inspect);
            if !rows.is_empty() {
                out.push_str(&head);
                out.push_str(" · ");
                out.push_str(&rows);
            }
            if let hcore::events::FixesData::NotWritten { detail, .. } = fixes
                && !detail.is_empty()
            {
                let detail = hcore::events::JoinedFrames(detail).to_string();
                for l in message(&detail, &ctx.redact, &ctx.rel).lines() {
                    out.push_str("  ");
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
    }
    // What it kept comes after what failed: an overflow line shows only the
    // first line, which must name a failure when there is one. The order and
    // the text are the box's, from the typed fields: the sandbox as its
    // `sandbox:` row names it, the matches as its `outputs:` row does.
    if let Some(sandbox) = &left.sandbox {
        out.push_str(&head);
        out.push_str(" · sandbox: ");
        out.push_str(sandbox);
        out.push('\n');
    }
    if let Some(kept) = kept_outputs(log_addr(rec), left, ctx.mode == RenderMode::Line) {
        out.push_str(&head);
        out.push_str(" · kept: ");
        out.push_str(&kept);
        out.push('\n');
    }
    out
}

/// The report's boxes: the first [`BOX_CAP`] failures in full, a blank line
/// between two, then one line for each further failure and
/// `N more: heph inspect failure --json <addr>` (the command takes the
/// address each line names). Failures only: a stop is not one, and the
/// caller leaves it out. A failure its streamed line told in full
/// ([`FailureRecord::told_in_full`]) has nothing here, and takes no place.
pub fn render_report<'a>(
    recs: impl IntoIterator<Item = &'a FailureRecord>,
    ctx: &RenderCtx,
) -> String {
    let mut out = String::new();
    let mut more = 0usize;
    // The overflow line of a streamed failure is cut before it is painted:
    // made once, when the first one needs it.
    let mut plain: Option<RenderCtx> = None;
    let recs = recs.into_iter().filter(|r| !r.told_in_full());
    for (i, rec) in recs.enumerate() {
        if i < BOX_CAP {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&render_failure(rec, ctx));
            continue;
        }
        if i == BOX_CAP {
            out.push('\n');
        }
        if rec.told_streamed() {
            // The streamed line told the exec failure. So this line is the
            // first after-exit line, with the fixes' fact when that line is
            // the failure_out's. It is cut to the width before it is
            // painted, as `one_line` is.
            let plain = plain.get_or_insert_with(|| RenderCtx {
                color: false,
                ..ctx.clone()
            });
            let lines = after_exit_lines(rec, plain);
            let mut first = lines.lines().next().unwrap_or_default().to_owned();
            if let Some(also) = fixes_after_not_kept(rec) {
                first.push_str(" · ");
                first.push_str(also);
            }
            let first = match ctx.width {
                Some(w) => cut_right(&first, w),
                None => Cow::Borrowed(first.as_str()),
            };
            out.push_str(&paint(&first, Tone::RedBold, ctx.color));
        } else {
            out.push_str(&one_line(rec, ctx));
        }
        out.push('\n');
        more += 1;
    }
    if more > 0 {
        // Writing to a `String` cannot fail.
        writeln!(out, "{more} more: heph inspect failure --json <addr>").unwrap_or_default();
    }
    out
}

/// The fixes' fact of a streamed failure whose failure_out was not kept
/// either. Its first after-exit line is the failure_out's, so without this
/// the overflow line past the cap would lose the fixes' fact. `None` when
/// the failure_out was kept or no fixes are told ([`after_exit_lines`]'
/// cases, from the typed fields).
fn fixes_after_not_kept(rec: &FailureRecord) -> Option<&'static str> {
    if rec.left_behind.as_ref()?.outputs_not_kept.is_empty() {
        return None;
    }
    fixes_fact(rec)
}

/// The write-back on failure, named in a word for a line that summarizes
/// (`fixes written` / `fixes not written`), from the typed fields: `None`
/// when no fixes are told ([`after_exit_lines`]' cases).
fn fixes_fact(rec: &FailureRecord) -> Option<&'static str> {
    use hcore::events::FixesData;
    match rec.left_behind.as_ref()?.fixes.as_ref()? {
        FixesData::Written { paths, .. } if paths.is_empty() => None,
        FixesData::Written { .. } => Some("fixes written"),
        FixesData::NotWritten { .. } => Some("fixes not written"),
    }
}

/// A failure past the report's cap, on one line cut to the width: its
/// header, its message's first line unless the header's status says it, then
/// what failed after the exit. The message never says the last part, so it
/// is named from the typed fields (`· failure_out not kept`, `· fixes
/// written` / `· fixes not written`).
pub fn one_line(rec: &FailureRecord, ctx: &RenderCtx) -> String {
    let mut line = format!("✗ {}", culprit_name(rec, ctx));
    if let Some(status) = status(rec) {
        line.push_str(" · ");
        line.push_str(&status);
    }
    if let Some(shown) = shown_message(rec) {
        let msg = message(shown, &ctx.redact, &ctx.rel);
        if let Some(first) = msg.lines().next().filter(|l| !l.is_empty()) {
            line.push_str(" · ");
            line.push_str(first);
        }
    }
    let not_kept = rec
        .left_behind
        .as_ref()
        .filter(|l| !l.outputs_not_kept.is_empty())
        .map(|_| "failure_out not kept");
    for fact in not_kept.into_iter().chain(fixes_fact(rec)) {
        line.push_str(" · ");
        line.push_str(fact);
    }
    let line = match ctx.width {
        Some(w) => cut_right(&line, w).into_owned(),
        None => line,
    };
    paint(&line, Tone::RedBold, ctx.color)
}

/// The one line a target whose output streamed to the terminal gets when
/// its process fails: `✗ //t · exit status 1 · heph log //t`, right after its
/// output, in the header's red bold under `color`.
///
/// It never hides a driver's own diagnostic. The message's lines, its causes
/// (`- ` each), its hints, then its [`network_row`] follow, each on an indented
/// line of its own, as the box would show them. They get `ctx`'s home redaction and
/// workspace-relative paths, as a box words them. Only `ctx.color` and those
/// two are read. No newline after the last.
pub fn streamed_exec_line(rec: &FailureRecord, ctx: &RenderCtx) -> String {
    let addr = log_addr(rec);
    let mut line = format!("✗ {}", clean_inline(addr));
    if let Some(status) = status(rec) {
        line.push_str(" · ");
        line.push_str(&status);
    }
    let mut line = paint(&line, Tone::RedBold, ctx.color);
    let pointer = format!(" · heph log {}", shell_quote(addr));
    line.push_str(&paint(&pointer, Tone::Dim, ctx.color));
    let d = &rec.diagnostic;
    if let Some(shown) = shown_message(rec) {
        let msg = message(shown, &ctx.redact, &ctx.rel);
        for l in msg.lines().filter(|l| !l.trim().is_empty()) {
            line.push_str("\n  ");
            line.push_str(l);
        }
    }
    for cause in &rec.causes {
        line.push_str("\n  - ");
        line.push_str(&message(cause, &ctx.redact, &ctx.rel));
    }
    if rec.more_causes > 0 {
        // Writing to a `String` cannot fail.
        write!(line, "\n  +{} more", rec.more_causes).unwrap_or_default();
    }
    for h in &d.hints {
        line.push_str("\n  ");
        line.push_str(&hint_text(h, ctx));
    }
    if let Some(row) = network(rec) {
        line.push_str("\n  ");
        line.push_str(&row);
    }
    line
}

/// The last line of a run without the TUI: `2 failed: //c:y, d/BUILD ·
/// 3 skipped`. It names at most [`TOTALS_NAMED`] culprits, each cut to
/// [`TOTALS_NAME_MAX`] columns, then `+N more` and the command that reads
/// one of the rest. So the line is bounded whatever the run's size.
/// Empty when nothing failed or was skipped. No newline.
pub fn totals_line<S: AsRef<str>>(failed: &[S], skipped: usize) -> String {
    let mut parts = Vec::new();
    if !failed.is_empty() {
        let named: Vec<String> = failed
            .iter()
            .take(TOTALS_NAMED)
            .map(|f| cut_right(&clean_inline(f.as_ref()), TOTALS_NAME_MAX).into_owned())
            .collect();
        let more = failed.len().saturating_sub(TOTALS_NAMED);
        let mut names = named.join(", ");
        if more > 0 {
            names.push_str(&format!(
                " +{} more (heph inspect failure --json <addr>)",
                hcore::units::thousands(more)
            ));
        }
        parts.push(format!(
            "{} failed: {names}",
            hcore::units::thousands(failed.len())
        ));
    }
    if skipped > 0 {
        parts.push(format!("{} skipped", hcore::units::thousands(skipped)));
    }
    parts.join(" · ")
}

/// The line a requested target that did not run gets as it ends:
/// `– //a:root skipped: //c:y failed`. No newline.
pub fn skipped_line(addr: &str, root: &str) -> String {
    format!(
        "– {} skipped: {} failed",
        clean_inline(addr),
        clean_inline(root)
    )
}

/// What `--fail-fast` stopped: a line for each target that was
/// running, `stopped by --fail-fast: //p:slow (was running)`, then how many
/// queued targets never started. Each line ends in a newline.
pub fn fail_fast_lines<S: AsRef<str>>(running: &[S], queued: usize) -> String {
    let mut out = String::new();
    for addr in running {
        out.push_str(&format!(
            "stopped by --fail-fast: {} (was running)\n",
            clean_inline(addr.as_ref())
        ));
    }
    if queued > 0 {
        out.push_str(&format!(
            "stopped by --fail-fast: {} queued {} never started\n",
            hcore::units::thousands(queued),
            if queued == 1 { "target" } else { "targets" }
        ));
    }
    out
}

/// A line of a framed excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameRow {
    /// A source line, numbered as in its file.
    Source { line: usize, text: String },
    /// A marker under the line above, or the label at the marker's end: no
    /// number.
    Marker(String),
}

/// The source file `loc` names, read from under `root`. `None` when there
/// is none there (a provider's builtin source, with no file on disk) or it
/// is over [`SOURCE_READ_CAP`]. Invalid UTF-8 reads as U+FFFD.
fn read_source(root: &Path, loc: &SourceLoc) -> Option<String> {
    let path = root.join(&loc.file);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > SOURCE_READ_CAP {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The excerpt of `source` (the located file as it is on disk) at `loc`,
/// framed as a log is. The span's lines are numbered, each is marked under
/// the span, and `label` (the near-miss hint) ends the last marker.
///
/// - `snippet` (the producer's lines, as it read them at eval) only says how
///   many lines the span covers. That is as many as `snippet` has when they
///   are still the file's lines there, else one. Its layout is never reused.
/// - Columns count chars, not bytes. A tab is laid out as spaces and the
///   marker follows it. A leading BOM and each line's CR are dropped.
/// - On one line the span is the token at `loc`: an identifier, a quoted
///   string, else one char. Over several lines it runs from `loc` to the
///   end of its last line.
/// - A line over [`SNIPPET_LINE_CAP`] chars is cut around the span, `…`
///   marking each cut, the whole within the cap.
/// - Control characters are shown escaped.
///
/// On `None` the caller names `file:line` with no excerpt. It is `None` when:
/// - the location names its file alone, with no position to excerpt;
/// - there is no source (a provider's builtin source, with no file on disk);
/// - the span is not in the source (the file was shortened since eval).
pub fn reframe(
    source: Option<&str>,
    snippet: Option<&str>,
    loc: &SourceLoc,
    label: Option<&str>,
) -> Option<Vec<FrameRow>> {
    let at = loc.at?;
    let source = source?;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let first = usize::try_from(at.line).ok()?.checked_sub(1)?;
    let col = usize::try_from(at.col).ok()?.saturating_sub(1);
    let lines: Vec<&str> = source
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .skip(first)
        .take(SNIPPET_LINES_CAP)
        .collect();
    let at = lines.first()?;
    if col > at.chars().count() {
        return None;
    }
    let span_lines = match snippet {
        Some(s) => {
            let given: Vec<&str> = s
                .lines()
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            let matches = given.len() > 1
                && given.len() <= lines.len()
                && given.iter().zip(&lines).all(|(a, b)| a == b);
            if matches { given.len() } else { 1 }
        }
        None => 1,
    };

    let mut rows = Vec::new();
    for (i, line) in lines.iter().take(span_lines).enumerate() {
        let trimmed = line.trim_end().chars().count();
        let (start, end) = if span_lines == 1 {
            (col, token_end(line, col))
        } else if i == 0 {
            (col, trimmed.max(col + 1))
        } else {
            let indent = line.chars().take_while(|c| c.is_whitespace()).count();
            (indent, trimmed)
        };
        let last = i + 1 == span_lines;
        let Shown {
            text,
            offset,
            width: span_w,
        } = show_line(line, start, end);
        rows.push(FrameRow::Source {
            line: first + i + 1,
            text,
        });
        if end <= start && span_lines > 1 {
            // A blank line inside the span: nothing to mark.
            continue;
        }
        let pad = " ".repeat(offset);
        match label.filter(|_| last) {
            Some(label) => {
                let tee = span_w / 2;
                rows.push(FrameRow::Marker(format!(
                    "{pad}{}┬{}",
                    "─".repeat(tee),
                    "─".repeat(span_w - tee - 1)
                )));
                rows.push(FrameRow::Marker(format!(
                    "{pad}{}╰── {label}",
                    " ".repeat(tee)
                )));
            }
            None => rows.push(FrameRow::Marker(format!("{pad}{}", "─".repeat(span_w)))),
        }
    }
    Some(rows)
}

/// The end (exclusive, in chars) of the token at char `start` of `line`: an
/// identifier, a quoted string to its closing quote, else one char.
fn token_end(line: &str, start: usize) -> usize {
    let mut chars = line.chars().skip(start).peekable();
    let Some(&c0) = chars.peek() else {
        return start + 1;
    };
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    if ident(c0) {
        return start + chars.take_while(|&c| ident(c)).count();
    }
    if c0 == '"' || c0 == '\'' {
        let mut escaped = false;
        for (n, c) in chars.enumerate().skip(1) {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                c if c == c0 => return start + n + 1,
                _ => {}
            }
        }
        return line.chars().count();
    }
    start + 1
}

/// A source line as an excerpt shows it, and where its span is.
struct Shown {
    text: String,
    /// The span's first column.
    offset: usize,
    /// The span's width in columns, at least 1.
    width: usize,
}

/// `line` with chars `start..end` the span: cut around it to
/// [`SNIPPET_LINE_CAP`] chars when longer, controls escaped, tabs laid out.
fn show_line(line: &str, start: usize, end: usize) -> Shown {
    let len = line.chars().count();
    let (from, to) = if len <= SNIPPET_LINE_CAP {
        (0, len)
    } else {
        // Two chars of the cap go to the ellipses.
        let budget = SNIPPET_LINE_CAP - 2;
        let from = start.saturating_sub(budget / 4).min(len - budget);
        (from, from + budget)
    };
    let start = start.clamp(from, to);
    let end = end.clamp(start, to);
    let range = |a: usize, b: usize| -> &str {
        let byte = |n: usize| line.char_indices().nth(n).map_or(line.len(), |(i, _)| i);
        line.get(byte(a)..byte(b)).unwrap_or("")
    };
    let lead = if from > 0 { ELLIPSIS } else { "" };
    let tail = if to < len { ELLIPSIS } else { "" };
    let before = format!("{lead}{}", range(from, start));
    let through = format!("{before}{}", range(start, end));
    let lay = |s: &str| expand_tabs(&escape_control(s)).into_owned();
    let offset = width(&lay(&before));
    let span = width(&lay(&through)).saturating_sub(offset).max(1);
    Shown {
        text: lay(&format!("{through}{}{tail}", range(end, to))),
        offset,
        width: span,
    }
}

/// `line` broken into rows at most `width` columns wide, by display width
/// (a CJK char takes two columns, a combining mark none).
///
/// - Breaks at a space, which the break consumes; a word wider than the
///   width breaks at a char boundary, never between a char and its
///   combining marks.
/// - A width of 0 is read as 1. A char wider than the width gets a row of
///   its own, so every char is shown and the wrap always ends.
/// - An SGR sequence (`ESC [ … m`, which only a colour-keeping log line
///   holds) takes no column and is never split.
/// - Leading spaces are kept. At least one row, empty for an empty line.
pub fn wrap(line: &str, width: usize) -> Vec<String> {
    wrap_with(line, width, width)
}

/// [`wrap`], the first row `first` columns wide and the rest `rest`.
fn wrap_with(line: &str, first: usize, rest: usize) -> Vec<String> {
    let limit = |rows: &Vec<String>| if rows.is_empty() { first } else { rest }.max(1);
    let body = line.trim_start_matches(' ');
    let indent = line.len() - body.len();
    let mut rows = Vec::new();
    let mut cur = " ".repeat(indent);
    let mut used = indent;
    // Whether the row holds a word yet, and the spaces before the next one:
    // the spaces at a break start no row.
    let mut has_word = false;
    let mut spaces = 0usize;
    for word in body.split(' ') {
        if word.is_empty() {
            spaces += 1;
            continue;
        }
        let w = styled_width(word);
        let gap = if has_word { spaces + 1 } else { 0 };
        spaces = 0;
        if has_word {
            if used + gap + w <= limit(&rows) {
                cur.extend(std::iter::repeat_n(' ', gap));
                cur.push_str(word);
                used += gap + w;
                continue;
            }
            rows.push(std::mem::take(&mut cur));
            used = 0;
        }
        has_word = true;
        if used + w <= limit(&rows) {
            cur.push_str(word);
            used += w;
            continue;
        }
        for (unit, uw) in units(word) {
            if uw > 0 && used > 0 && used + uw > limit(&rows) {
                rows.push(std::mem::take(&mut cur));
                used = 0;
            }
            cur.push_str(unit);
            used += uw;
        }
    }
    rows.push(cur);
    rows
}

/// `s`'s display units: each char with its width, an SGR sequence whole
/// with none.
fn units(s: &str) -> impl Iterator<Item = (&str, usize)> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let c = rest.chars().next()?;
        let n = if c == '\x1b' {
            sgr_len(rest).unwrap_or(c.len_utf8())
        } else {
            c.len_utf8()
        };
        let (unit, after) = rest.split_at(n);
        rest = after;
        let w = if n > c.len_utf8() {
            0
        } else {
            c.width().unwrap_or(0)
        };
        Some((unit, w))
    })
}

/// `s`'s width in columns, an SGR sequence taking none.
fn styled_width(s: &str) -> usize {
    units(s).map(|(_, w)| w).sum()
}

/// A shown log line's tabs as spaces up to the next [`TAB_STOP`], columns
/// counted as the terminal shows them: a kept SGR takes none. Display only:
/// the log keeps its tabs.
fn expand_log_tabs(line: &str) -> Cow<'_, str> {
    if !line.contains('\t') {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len() + TAB_STOP);
    let mut col = 0;
    for (unit, w) in units(line) {
        if unit == "\t" {
            let pad = TAB_STOP - col % TAB_STOP;
            out.extend(std::iter::repeat_n(' ', pad));
            col += pad;
        } else {
            out.push_str(unit);
            col += w;
        }
    }
    Cow::Owned(out)
}

#[derive(Debug, Clone, Copy)]
enum Tone {
    Plain,
    Dim,
    Red,
    RedBold,
    White,
}

fn paint(s: &str, tone: Tone, color: bool) -> String {
    if !color || s.is_empty() {
        return s.to_owned();
    }
    match tone {
        Tone::Plain => s.to_owned(),
        Tone::Dim => s.dim().to_string(),
        Tone::Red => s.red().to_string(),
        Tone::RedBold => s.red().bold().to_string(),
        Tone::White => s.white().to_string(),
    }
}

/// The indent of a box's rows, and of a wrapped row's continuation.
const ROW_INDENT: &str = "  ";
const CONT_INDENT: &str = "    ";

/// A box being written.
struct BoxWriter<'a> {
    out: String,
    ctx: &'a RenderCtx,
}

impl<'a> BoxWriter<'a> {
    fn new(ctx: &'a RenderCtx) -> Self {
        Self {
            out: String::new(),
            ctx,
        }
    }

    /// `✗ name · status`, wrapped like a row.
    fn header(&mut self, name: &str, status: Option<&str>) {
        let color = self.ctx.color;
        let plain = match status {
            Some(s) => format!("✗ {name} · {s}"),
            None => format!("✗ {name}"),
        };
        let rows = match self.ctx.width {
            Some(w) => wrap_with(&plain, w, w.saturating_sub(ROW_INDENT.len())),
            None => vec![plain],
        };
        if let ([_], Some(s)) = (rows.as_slice(), status) {
            // One row: the mark and name red, the status plain.
            self.out
                .push_str(&paint(&format!("✗ {name}"), Tone::RedBold, color));
            self.out.push_str(&paint(" · ", Tone::Dim, color));
            self.out.push_str(s);
            self.out.push('\n');
            return;
        }
        for (i, row) in rows.iter().enumerate() {
            let indent = if i == 0 { "" } else { ROW_INDENT };
            self.out.push_str(indent);
            self.out.push_str(&paint(row, Tone::RedBold, color));
            self.out.push('\n');
        }
    }

    /// One row of heph's text, wrapped, continuations indented further.
    fn row(&mut self, text: &str) {
        let text = expand_tabs(text);
        let rows = match self.ctx.width {
            Some(w) => wrap_with(
                &text,
                w.saturating_sub(ROW_INDENT.len()),
                w.saturating_sub(CONT_INDENT.len()),
            ),
            None => vec![text.into_owned()],
        };
        for (i, row) in rows.iter().enumerate() {
            self.out
                .push_str(if i == 0 { ROW_INDENT } else { CONT_INDENT });
            self.out.push_str(row);
            self.out.push('\n');
        }
    }

    /// A located excerpt: numbered source lines and their markers.
    fn excerpt(&mut self, label: &str, rows: &[FrameRow]) {
        let last = rows
            .iter()
            .filter_map(|r| match r {
                FrameRow::Source { line, .. } => Some(*line),
                FrameRow::Marker(_) => None,
            })
            .max()
            .unwrap_or(1);
        let frame = Frame::numbered(last, self.ctx.color);
        frame.open(&mut self.out, label);
        for row in rows {
            match row {
                FrameRow::Source { line, text } => {
                    frame.line(&mut self.out, Some(*line), text, Tone::Plain, None);
                }
                FrameRow::Marker(text) => {
                    frame.line(&mut self.out, None, text, Tone::Red, None);
                }
            }
        }
        frame.close(&mut self.out);
    }

    /// A `--frozen` check's diff, additions green and deletions red, by each
    /// line's [`DiffOp`]; `…` when lines were cut.
    fn diff(&mut self, diff: &FrozenDiff) {
        let color = self.ctx.color;
        let frame = Frame {
            numbers: None,
            color,
        };
        frame.open(&mut self.out, "diff");
        for DiffLine { op, text } in &diff.lines {
            let line = escape_control(text);
            let styled = match op {
                DiffOp::Added if color => line.green().to_string(),
                DiffOp::Removed if color => line.red().to_string(),
                DiffOp::Added
                | DiffOp::Removed
                | DiffOp::Header
                | DiffOp::Context
                | DiffOp::Note => line.into_owned(),
            };
            frame.line(&mut self.out, None, &styled, Tone::Plain, None);
        }
        if diff.truncated {
            frame.line(&mut self.out, None, ELLIPSIS, Tone::Plain, None);
        }
        frame.close(&mut self.out);
    }

    /// The log `log` names, or why it is not shown: replaced by a newer
    /// failed run, cleared, or unreadable. A streamed log is the pointer, when
    /// `heph log` can open it. A log of 0 bytes shows nothing.
    fn log(&mut self, rec: &FailureRecord, log: &LogRef) {
        let addr = log_addr(rec);
        let readable = rec
            .left_behind
            .as_ref()
            .map_or(log.path.is_some(), log_readable);
        let counted = usize::try_from(log.lines).unwrap_or(usize::MAX);
        if let Some(tail) = &log.memory_tail {
            let start = counted.saturating_sub(tail.lines().count()) + 1;
            self.tail(addr, tail, start, rec.streamed, readable);
            return;
        }
        let open = match failure_log::open_tail(log, self.ctx.log_lines, TAIL_MAX_BYTES) {
            TailRead::Stream(open) | TailRead::CannotTell(open) => open,
            TailRead::Replaced => {
                self.row(&format!(
                    "log replaced by a newer failed run: heph log {}",
                    shell_quote(addr)
                ));
                return;
            }
            TailRead::Cleared => {
                self.row(LOG_CLEARED);
                return;
            }
            TailRead::Unreadable(e) => {
                self.unreadable(&e);
                return;
            }
        };
        // A log of 0 bytes, by its length: the run wrote nothing, and there
        // is nothing to show.
        if open.len == 0 {
            return;
        }
        if rec.streamed && readable {
            // The user saw it: no line of it, only how long it is. A log
            // `heph log` cannot open gets its tail instead.
            let total = match counted {
                0 => failure_log::count_lines(&open.file)
                    .ok()
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                n => n,
            };
            self.tail(addr, "", total.saturating_add(1), true, readable);
            return;
        }
        let mut bytes = Vec::new();
        match open.stream(&mut bytes) {
            Ok(stats) => {
                // The stream leaves off the last line's newline; put it back
                // so a last line that is empty is still counted and shown.
                if stats.lines > 0 {
                    bytes.push(b'\n');
                }
                let start = usize::try_from(stats.start_line).unwrap_or(usize::MAX);
                self.tail(
                    addr,
                    &String::from_utf8_lossy(&bytes),
                    start,
                    false,
                    readable,
                );
            }
            Err(e) => self.unreadable(&e),
        }
    }

    fn unreadable(&mut self, e: &std::io::Error) {
        let e = e.to_string();
        self.row(&format!(
            "log could not be read: {}",
            message(&e, &self.ctx.redact, &self.ctx.rel)
        ));
    }

    /// The tail `text`, whose first line is line `start` of the log, as
    /// [`tail_rows`] decides, in a `log · N lines` frame.
    fn tail(&mut self, addr: &str, text: &str, start: usize, streamed: bool, readable: bool) {
        push_tail(
            &mut self.out,
            self.ctx,
            addr,
            text,
            start,
            streamed,
            readable,
        );
    }
}

/// The tail `text` of `addr`'s log, whose first line is line `start` of the
/// log, framed as a box frames it ([`tail_rows`], [`render_log_box`]).
fn push_tail(
    out: &mut String,
    ctx: &RenderCtx,
    addr: &str,
    text: &str,
    start: usize,
    streamed: bool,
    readable: bool,
) {
    let text = ctx.redact.apply_log(text);
    let rows = tail_rows(addr, &text, start, streamed, readable, ctx.log_lines);
    let total = log_line_count(&text, start);
    let label = format!(
        "log · {} {}",
        hcore::units::thousands(total),
        if total == 1 { "line" } else { "lines" }
    );
    render_log_box(out, &rows, &label, ctx.width, ctx.color);
}

/// A log tail held in memory, with no file on disk: the log of a run whose
/// outputs are credential material, already scrubbed. It is framed exactly
/// as a box frames a record's [`LogRef::memory_tail`], for a renderer that
/// draws a failure no record carries. `lines` is the log's line count as the
/// slot counted it (0 when it kept no file). Nothing when `tail` is empty.
pub fn render_memory_tail(out: &mut String, tail: &str, lines: u64, ctx: &RenderCtx) {
    if tail.is_empty() {
        return;
    }
    let counted = usize::try_from(lines).unwrap_or(usize::MAX);
    let start = counted.saturating_sub(tail.lines().count()) + 1;
    // No file `heph log` could open: the tail is shown, never a pointer.
    push_tail(out, ctx, "", tail, start, false, false);
}

/// A frame's gutter: line numbers this wide, or none.
struct Frame {
    numbers: Option<usize>,
    color: bool,
}

impl Frame {
    /// A frame numbering lines up to `last`.
    fn numbered(last: usize, color: bool) -> Self {
        Self {
            numbers: Some(last.max(1).to_string().len()),
            color,
        }
    }

    /// The gutter before the `╭`/`│`/`╰` column: a line number's field and
    /// the space after it, so the corners line up with the bar.
    fn pad(&self) -> String {
        " ".repeat(self.numbers.map_or(0, |w| w + 1))
    }

    fn open(&self, out: &mut String, label: &str) {
        let label = format!("╭─[{}]", clean_inline(label));
        out.push_str(&format!(
            "  {}{}\n",
            self.pad(),
            paint(&label, Tone::White, self.color)
        ));
    }

    fn close(&self, out: &mut String) {
        out.push_str(&format!(
            "  {}{}\n",
            self.pad(),
            paint("╰────", Tone::White, self.color)
        ));
    }

    /// One line, numbered `num` (blank for a marker or a note), wrapped to
    /// `width` columns with blank-numbered continuations.
    fn line(
        &self,
        out: &mut String,
        num: Option<usize>,
        text: &str,
        tone: Tone,
        width: Option<usize>,
    ) {
        let gutter = self.numbers.map_or(0, |w| w + 1);
        let rows = match width {
            Some(w) => wrap(text, w.saturating_sub(2 + gutter + 2)),
            None => vec![text.to_owned()],
        };
        let bar = paint("│", Tone::White, self.color);
        for (i, row) in rows.iter().enumerate() {
            let field = match (self.numbers, num.filter(|_| i == 0)) {
                (Some(w), Some(n)) => {
                    format!("{} ", paint(&format!("{n:>w$}"), Tone::Dim, self.color))
                }
                _ => self.pad(),
            };
            out.push_str(&format!(
                "  {field}{bar} {}\n",
                paint(row, tone, self.color)
            ));
        }
    }
}

/// A log tail in its frame, indented two spaces. The gutter's line numbers
/// are those of the whole log (the last 10 lines of a 100-line log read
/// 91–100).
///
/// `rows` ([`tail_rows`]) decides what is shown. A note with no line (a
/// streamed tail's pointer) is one dim row and no frame. The earlier-lines
/// note opens the frame. The lines go through [`escape_log_tail`], keep
/// their SGR colours with `color`, have their tabs expanded to [`TAB_STOP`],
/// and wrap at `width` when given.
///
/// ```text
///      ╭─[log]
///      │ … 90 earlier lines
///   91 │ line one
///   92 │ line two
///      ╰────
/// ```
pub fn render_log_box(
    out: &mut String,
    rows: &TailRows<'_>,
    label: &str,
    width: Option<usize>,
    color: bool,
) {
    let note = rows.note.as_deref().map(clean_inline);
    if rows.shown.is_empty() {
        if let Some(note) = note {
            out.push_str(&format!("  {}\n", paint(&note, Tone::Dim, color)));
        }
        return;
    }
    let escaped = escape_log_tail(rows.shown, color);
    let lines: Vec<&str> = escaped.lines().collect();
    let frame = Frame::numbered(rows.first_line + lines.len().saturating_sub(1), color);
    frame.open(out, label);
    if let Some(note) = note {
        frame.line(out, None, &note, Tone::Dim, width);
    }
    for (i, line) in lines.iter().enumerate() {
        let line = expand_log_tabs(line);
        frame.line(out, Some(rows.first_line + i), &line, Tone::Plain, width);
    }
    frame.close(out);
}

#[cfg(test)]
mod tests;
