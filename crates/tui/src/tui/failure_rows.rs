//! The rows a failure ends with: where its log is, what became of its
//! sandbox, what it kept and wrote back, and how to read its log.
//!
//! Two places print them: the CI end-of-run box (`src/commands/errors.rs`)
//! and the line backend's live failure block
//! ([`CiProgressView`](crate::tui::CiProgressView)). Both render them here,
//! so the two cannot word them differently.

use hcore::events::{FixesData, LeftBehindData};
use hcore::failure::NetworkData;

/// How many written-back paths the rows name before they point at
/// `fixes.txt`.
pub const FIXES_SHOWN: usize = 10;

/// `s` as one shell word, so a printed command pastes as-is. A path that
/// cannot be quoted (a NUL byte) is printed raw: it could not be passed to a
/// command either.
pub fn shell_quote(s: &str) -> std::borrow::Cow<'_, str> {
    shlex::try_quote(s).unwrap_or(std::borrow::Cow::Borrowed(s))
}

/// What the rows end with ([`left_behind_rows_in`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogRow<'a> {
    /// No `log:` row. A failure before the run never had a log, so there is
    /// nothing to name and nothing to call missing.
    Omit,
    /// `log: heph log <addr>`, or `log: none kept`, followed by why in
    /// parentheses when the caller knows.
    Show(Option<&'a str>),
}

/// The rows, each indented two spaces and ending in a newline, in the box's
/// order: `full log:`, an unusual `sandbox:`, `outputs:`,
/// `failure_out not kept:`, the write-back, then `log:`.
///
/// The `log:` row gives the command that reads the log without its path, so
/// an agent can run it as it is. It says "none kept" when the engine cannot
/// open a log. When nobody asked the engine, the row appears only if a log
/// was kept on disk.
///
/// `paths` is false for a screen that must not show the paths into heph's
/// home, such as the report after the TUI. Then there is no `full log:` row
/// (the `log:` row names the command), and `outputs:` points at
/// `heph inspect failure` instead of the slot's `out/`. A kept sandbox is
/// named either way, because the user asked for it. `log_row` says whether a
/// `log:` row ends them, and why none was kept when that is known.
///
/// What failed after the exit is read from `left` itself, so no caller can
/// leave it out: why the `failure_out` was not kept, and the error of the
/// write-back. A record's message never says them. `word` words each of
/// those texts as the caller words error text (redacted, relative, escaped).
pub fn left_behind_rows_in(
    addr: &str,
    left: &LeftBehindData,
    paths: bool,
    log_row: LogRow<'_>,
    word: impl Fn(&str) -> String,
) -> String {
    // Each fact's frames are joined here, to print, and only here.
    let joined = |frames: &[String]| {
        (!frames.is_empty()).then(|| word(&hcore::events::JoinedFrames(frames).to_string()))
    };
    let not_kept = joined(&left.outputs_not_kept);
    let fixes_detail = match &left.fixes {
        Some(FixesData::NotWritten { detail, .. }) => joined(detail),
        _ => None,
    };
    let mut out = String::new();
    if paths && let Some(path) = &left.log_path {
        out.push_str(&format!("  full log: {path}\n"));
    }
    if let Some(sandbox) = &left.sandbox {
        out.push_str(&format!("  sandbox: {sandbox}\n"));
    }
    if let Some(kept) = kept_outputs(addr, left, paths) {
        out.push_str(&format!("  outputs: {kept}\n"));
    }
    if let Some(why) = &not_kept {
        rows_of(&mut out, "  failure_out not kept: ", why);
    }
    match (&left.fixes, fixes_detail.as_deref()) {
        (None, _) => {}
        // The write's error says why on the row itself, as the streamed
        // line words it. This matches the typed cause, never the words of
        // the reason, which can change.
        (
            Some(FixesData::NotWritten {
                cause: Some(hcore::events::NotWrittenCause::WriteFailed),
                ..
            }),
            Some(detail),
        ) => rows_of(&mut out, "  fixes not written: the write failed: ", detail),
        (Some(fixes), detail) => {
            fixes_rows(&mut out, "  ", fixes, (!paths).then_some(addr));
            if matches!(fixes, FixesData::NotWritten { .. })
                && let Some(detail) = detail
            {
                for l in detail.lines() {
                    out.push_str("    ");
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
    }
    let LogRow::Show(why) = log_row else {
        return out;
    };
    if log_readable(left) {
        out.push_str(&format!("  log: heph log {}\n", shell_quote(addr)));
    } else if left.log_readable == Some(false) {
        match why {
            Some(why) => out.push_str(&format!("  log: none kept ({why})\n")),
            None => out.push_str("  log: none kept\n"),
        }
    }
    out
}

/// The row that leads from the failure of `addr` to `heph inspect network`. It
/// says what the run got of the CAs added to this machine. `state` is that of a
/// [`NetworkData`].
///
/// `None` if the machine has nothing to add, because the network is then the same
/// as without heph. Also `None` for a state from a newer heph.
pub fn network_row(addr: &str, state: &str) -> Option<String> {
    let what = match state {
        NetworkData::APPLIED => {
            return Some(format!(
                "network: with the CAs added to this machine · for a certificate error: \
                 heph inspect network {} --check <host>",
                shell_quote(addr)
            ));
        }
        NetworkData::RUNNER_UNANSWERED => {
            "without the CAs added to this machine, because of its runner"
        }
        NetworkData::DISCOVERY_FAILED => {
            "without the CAs added to this machine, because heph could not prepare them"
        }
        NetworkData::OFF => {
            "without the CAs added to this machine, because HEPH_ADDED_CAS is `off`"
        }
        _ => return None,
    };
    let addr = shell_quote(addr);
    Some(format!("network: {what} · heph inspect network {addr}"))
}

/// The kept `failure_out` matches, as the box's `outputs:` row and a
/// streamed failure's `kept:` line name them: what was kept, then where.
/// That is the slot's `out/` when `paths`, else the command that lists them
/// (`report/ (1 file) · heph inspect failure //t`). `None` when the run kept
/// none ([`LeftBehindData::outputs`]).
pub fn kept_outputs(addr: &str, left: &LeftBehindData, paths: bool) -> Option<String> {
    let outputs = left.outputs.as_ref()?;
    let what = kept_groups(left);
    Some(if paths && what.is_empty() {
        outputs.clone()
    } else if paths {
        format!("{what} · {outputs}")
    } else {
        let what = if what.is_empty() { "kept" } else { &what };
        format!("{what} · heph inspect failure {}", shell_quote(addr))
    })
}

/// `head` and `text`'s first line as one row, its further lines four spaces
/// in, under the row: each ending in a newline.
fn rows_of(out: &mut String, head: &str, text: &str) {
    let mut lines = text.lines();
    out.push_str(head);
    out.push_str(lines.next().unwrap_or_default());
    out.push('\n');
    for l in lines {
        out.push_str("    ");
        out.push_str(l);
        out.push('\n');
    }
}

/// The kept `failure_out` groups, as a row names them: `report/ (3 files),
/// a.txt +2 more`. Empty when the slot counted none.
fn kept_groups(left: &LeftBehindData) -> String {
    let mut groups: Vec<String> = left
        .kept
        .iter()
        .map(|g| {
            let name = crate::tui::text::clean_inline(&g.name);
            match (g.dir, g.files) {
                (false, _) => name.into_owned(),
                (true, 1) => format!("{name}/ (1 file)"),
                (true, n) => format!(
                    "{name}/ ({} files)",
                    hcore::units::thousands(usize::try_from(n).unwrap_or(usize::MAX))
                ),
            }
        })
        .collect();
    if left.kept_more > 0 {
        groups.push(format!("+{} more", left.kept_more));
    }
    groups.join(", ")
}

/// The `took down:` row of a culprit others failed because of: the first
/// few by name, then `+N more`. `None` when it took down nothing.
pub fn took_down_row(td: &hcore::events::TookDownData) -> Option<String> {
    if td.total == 0 {
        return None;
    }
    let mut named = td
        .named
        .iter()
        .map(|a| crate::tui::text::clean_inline(a).into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    let more = td
        .total
        .saturating_sub(u64::try_from(td.named.len()).unwrap_or(u64::MAX));
    if more > 0 {
        named.push_str(&format!(" +{more} more"));
    }
    Some(format!("took down: {named}"))
}

/// A path of more targets than this is elided in text. Eliding a shorter one
/// would hide a single hop at most.
const PATH_SHOWN_WHOLE: usize = 5;

/// A culprit's path in text: whole up to [`PATH_SHOWN_WHOLE`] targets, else
/// the requested target, the first hop and the last two, the middle counted
/// (`a → b → … 3 more (--json has the full path) … → f → g`). The last edge
/// is the one to edit, so it is always shown. `--json` carries the whole
/// path; only text elides it.
fn elide_path<S: AsRef<str>>(path: &[S]) -> String {
    let shown = |p: &[S]| {
        p.iter()
            .map(|a| crate::tui::text::clean_inline(a.as_ref()).into_owned())
            .collect::<Vec<_>>()
            .join(" → ")
    };
    match path_elision(path) {
        (head, 0, _) => shown(head),
        (head, hidden, tail) => format!(
            "{} → … {hidden} more (--json has the full path) … → {}",
            shown(head),
            shown(tail),
        ),
    }
}

/// The one elision rule, for text and for `--json`'s skipped records. It
/// returns `(head, hidden, tail)`. A path of more than [`PATH_SHOWN_WHOLE`]
/// targets keeps the requested target and the first hop in `head` and the
/// last two in `tail`; `hidden` counts the targets between. A shorter path is
/// `(path, 0, [])`.
pub fn path_elision<T>(path: &[T]) -> (&[T], usize, &[T]) {
    if path.len() > PATH_SHOWN_WHOLE
        && let (Some(head), Some(tail)) = (path.get(..2), path.get(path.len().saturating_sub(2)..))
    {
        return (head, path.len().saturating_sub(4), tail);
    }
    (path, 0, &[])
}

/// The rows a culprit's box prints for how the request reached it, each
/// ending in a newline and without indentation. `path` goes from a requested
/// target to the culprit, inclusive. For a source file that did not
/// evaluate, it ends at the address that led into the file.
/// - `reached by: //a:root → //b:x → //c:y`, elided as [`elide_path`] does;
///   none when the culprit was itself requested (a path of one);
/// - for a `file` culprit, the edge into it: `evaluated while looking up
///   //d:t, a dependency of //c:y`, or `evaluated while looking up //d:t,
///   which was requested`. It states only what heph knows: looking the
///   address up evaluated this file. It never says the file defines the
///   address: the file did not evaluate, and another provider may define it.
pub fn reached_by_rows<S: AsRef<str>>(path: &[S], file: bool) -> Vec<String> {
    let mut rows = Vec::new();
    let (to, entry) = match (file, path) {
        (true, [to @ .., entry]) => (to, Some(entry.as_ref())),
        _ => (path, None),
    };
    if to.len() > 1 {
        rows.push(format!("reached by: {}", elide_path(to)));
    }
    if let Some(entry) = entry {
        let entry = crate::tui::text::clean_inline(entry);
        rows.push(match to.last() {
            Some(from) => format!(
                "evaluated while looking up {entry}, a dependency of {}",
                crate::tui::text::clean_inline(from.as_ref())
            ),
            None => format!("evaluated while looking up {entry}, which was requested"),
        });
    }
    rows
}

/// Whether `heph log` can read the log `left` describes: the engine's answer
/// when it gave one, else whether a log was kept on disk.
pub fn log_readable(left: &LeftBehindData) -> bool {
    left.log_readable.unwrap_or(left.log_path.is_some())
}

/// What a failure box prints of a log tail. It is decided here once for the
/// three boxes (the report after the TUI, the line backend's live block, the
/// CI end-of-run box), so they cannot word it or count it differently.
#[derive(Debug, PartialEq, Eq)]
pub struct TailRows<'a> {
    /// The row printed before the tail's lines, or in their place: the
    /// pointer of a tail that streamed to a terminal, or `… N earlier lines`
    /// when the log has lines the tail does not show.
    pub note: Option<String>,
    /// The tail's lines to show, a suffix of the tail as given (neutralize
    /// it with [`escape_log_tail`](crate::tui::text::escape_log_tail) before
    /// printing). Empty when `note` stands in for the tail.
    pub shown: &'a str,
    /// The 1-based number, in the whole log, of `shown`'s first line.
    pub first_line: usize,
}

/// The number of lines in the log whose tail is `text`, starting at its line
/// `start_line`: the lines before the tail plus the tail's own. A log carries
/// no total; this is the one place it is worked out.
pub fn log_line_count(text: &str, start_line: usize) -> usize {
    start_line.saturating_sub(1) + text.lines().count()
}

/// What a box shows of the tail `text` of `addr`'s log, whose first line is
/// line `start_line` of the log, showing at most `max_lines` of it.
///
/// A run that wrote nothing has no tail to pass: its log is 0 bytes long, and
/// no reader returns a tail for it. So nothing here handles that case.
/// - `streamed` (its output reached a terminal while it ran, so the user saw
///   it there) and `readable` (`heph log` can open the log): the pointer
///   `(output not shown here: N lines · heph log //t)` and no line of the
///   tail. N is [`log_line_count`].
/// - Otherwise: the tail's last `max_lines` lines, after an
///   `… N earlier lines` row when the log has lines before them. The row
///   names no command: the box's own `log:` / `full log:` row does, and
///   says when there is none. A streamed tail whose log cannot be opened is
///   shown too, because a pointer to it would leave nothing to read.
pub fn tail_rows<'a>(
    addr: &str,
    text: &'a str,
    start_line: usize,
    streamed: bool,
    readable: bool,
    max_lines: usize,
) -> TailRows<'a> {
    let first = start_line.max(1);
    let before = first - 1;
    let in_tail = text.lines().count();
    let total = log_line_count(text, start_line);
    // `1 line`, `1,500 lines`, `3 earlier lines`.
    let lines = |n: usize, noun: &str| {
        format!(
            "{} {noun}{}",
            hcore::units::thousands(n),
            if n == 1 { "" } else { "s" }
        )
    };
    if streamed && readable {
        let note = format!(
            "(output not shown here: {} · heph log {})",
            lines(total, "line"),
            shell_quote(addr)
        );
        return TailRows {
            note: Some(note),
            shown: "",
            first_line: first,
        };
    }
    let skip = in_tail.saturating_sub(max_lines);
    let shown = match skip.checked_sub(1) {
        None => text,
        Some(k) => text
            .match_indices('\n')
            .nth(k)
            .and_then(|(i, _)| text.get(i + 1..))
            .unwrap_or(""),
    };
    let earlier = before + skip;
    TailRows {
        note: (earlier > 0).then(|| format!("… {}", lines(earlier, "earlier line"))),
        shown,
        first_line: first + skip,
    }
}

/// `+N more (full list: where)`, or `(full list: where)` when every path
/// was named.
fn push_full_list(out: &mut String, more: usize, where_: &str) {
    if more > 0 {
        out.push_str(&format!("    +{more} more (full list: {where_})\n"));
    } else {
        out.push_str(&format!("    (full list: {where_})\n"));
    }
}

/// The rows of a failed `in_place` run's write-back: the files it changed and
/// how to undo that, or why it changed nothing. A write-back that matched the
/// tree already says nothing.
///
/// The restore hint runs git in the root the fixes were written under (`-C`),
/// since the paths are workspace-relative and the user's cwd may be anywhere.
/// It passes `--literal-pathspecs`, since git reads a pathspec as a glob:
/// `web/[id].ts` would also revert `web/i.ts`. It restores the index version,
/// so it says that uncommitted edits to those files are lost.
///
/// `inspect` is the failure's address on a screen that names no path into
/// heph's home. The slot's fixes list is then named by the command that
/// prints it, never by its path. `head_indent` starts the first row: the
/// box's two spaces, or nothing when the rows follow a streamed failure's
/// `✗ <addr> · `. The rows under it keep their indent.
pub fn fixes_rows(out: &mut String, head_indent: &str, fixes: &FixesData, inspect: Option<&str>) {
    const RESTORE: &str =
        "  restore with (takes the index version; uncommitted edits to these files are lost):\n";
    match fixes {
        FixesData::Written { paths, .. } if paths.is_empty() => {}
        FixesData::Written {
            root,
            paths,
            list,
            paths_more,
        } => {
            let git = format!("git -C {} --literal-pathspecs checkout", shell_quote(root));
            out.push_str(head_indent);
            out.push_str(
                "fixes written, target still failed (re-run to verify; \
                 codegen = \"in_place_on_success\" opts out):\n",
            );
            for p in paths.iter().take(FIXES_SHOWN) {
                out.push_str(&format!("    {}\n", crate::tui::text::clean_inline(p)));
            }
            // A record names the first paths and counts the rest.
            let more = paths.len().saturating_sub(FIXES_SHOWN)
                + usize::try_from(*paths_more).unwrap_or(usize::MAX);
            // A path a terminal cannot show as typed goes through the list
            // too: the restore below would not paste back as written.
            let unprintable = paths.iter().any(|p| p.chars().any(char::is_control));
            match (list, inspect) {
                (Some(_), Some(inspect)) if more > 0 || unprintable => {
                    let addr = shell_quote(inspect);
                    push_full_list(out, more, &format!("heph inspect failure {addr}"));
                    out.push_str(RESTORE);
                    out.push_str(&format!(
                        "    {git} --pathspec-from-file=<the fixes file heph inspect failure \
                         {addr} names>\n"
                    ));
                }
                (Some(list), _) if more > 0 || unprintable => {
                    push_full_list(out, more, list);
                    // The list is one path per line, which is what git's
                    // `--pathspec-from-file` reads: no xargs word splitting.
                    out.push_str(RESTORE);
                    out.push_str(&format!(
                        "    {git} --pathspec-from-file={}\n",
                        shell_quote(list)
                    ));
                }
                _ => {
                    if more > 0 {
                        out.push_str(&format!("    +{more} more\n"));
                    }
                    // With no list to point at, the hint names every path:
                    // a truncated restore would silently leave files behind.
                    let quoted: Vec<_> = paths.iter().map(|p| shell_quote(p)).collect();
                    out.push_str(RESTORE);
                    out.push_str(&format!("    {git} -- {}\n", quoted.join(" ")));
                }
            }
        }
        FixesData::NotWritten { reason, .. } => {
            out.push_str(&format!("{head_indent}fixes not written: {reason}\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows with the paths shown, a `log:` row, and each text as is.
    fn left_behind_rows(addr: &str, left: &LeftBehindData) -> String {
        left_behind_rows_in(addr, left, true, LogRow::Show(None), str::to_owned)
    }

    /// What failed after the exit is read from what the run left behind, so
    /// a caller cannot leave it out, and each text is worded by the caller.
    /// A fact of several frames is joined only here, to print, as `{e:#}`
    /// prints a chain.
    #[test]
    fn the_after_exit_facts_come_from_what_was_left_behind() {
        let left = LeftBehindData {
            outputs_not_kept: vec!["create output tar".into(), "disk full\nretry".into()],
            fixes: Some(FixesData::NotWritten {
                reason: "the write failed".into(),
                detail: vec!["write p/a".into(), "permission denied".into()],
                cause: Some(hcore::events::NotWrittenCause::WriteFailed),
            }),
            ..LeftBehindData::default()
        };
        assert_eq!(
            left_behind_rows_in("//p:x", &left, true, LogRow::Omit, |s| s.to_uppercase()),
            "  failure_out not kept: CREATE OUTPUT TAR: DISK FULL\n\
             \x20   RETRY\n\
             \x20 fixes not written: the write failed: WRITE P/A: PERMISSION DENIED\n"
        );
    }

    /// The `reached by:` rows of a target culprit whose path has `n`
    /// targets, named `a`, `b`, … (the culprit last).
    fn reached(n: u8) -> Vec<String> {
        let path: Vec<String> = (b'a'..b'a' + n)
            .map(|c| char::from(c).to_string())
            .collect();
        reached_by_rows(&path, false)
    }

    /// A culprit that was itself requested has no `reached by:` row.
    #[test]
    fn elide_path_1_targets() {
        assert!(reached(1).is_empty());
    }

    #[test]
    fn elide_path_2_targets() {
        assert_eq!(reached(2), ["reached by: a → b"]);
    }

    #[test]
    fn elide_path_3_targets() {
        assert_eq!(reached(3), ["reached by: a → b → c"]);
    }

    #[test]
    fn elide_path_4_targets() {
        assert_eq!(reached(4), ["reached by: a → b → c → d"]);
    }

    /// Eliding five would hide one hop: printed whole.
    #[test]
    fn elide_path_5_targets() {
        assert_eq!(reached(5), ["reached by: a → b → c → d → e"]);
    }

    /// The requested target, the first hop and the last two; at least two
    /// hops hidden.
    #[test]
    fn elide_path_6_targets() {
        assert_eq!(
            reached(6),
            ["reached by: a → b → … 2 more (--json has the full path) … → e → f"]
        );
    }

    #[test]
    fn elide_path_7_targets() {
        assert_eq!(
            reached(7),
            ["reached by: a → b → … 3 more (--json has the full path) … → f → g"]
        );
    }

    /// A file culprit's path ends at the address that led into it. The
    /// `evaluated while` row names that edge, and `reached by:` stops at the
    /// target that declares the dependency.
    #[test]
    fn file_culprit_rows_name_the_edge_into_the_file() {
        let path = ["//a:root", "//b:x", "//c:y", "//d:t"];
        assert_eq!(
            reached_by_rows(&path, true),
            [
                "reached by: //a:root → //b:x → //c:y",
                "evaluated while looking up //d:t, a dependency of //c:y",
            ]
        );
        assert_eq!(
            reached_by_rows(&["//a:root", "//d:t"], true),
            ["evaluated while looking up //d:t, a dependency of //a:root"]
        );
        assert_eq!(
            reached_by_rows(&["//d:t"], true),
            ["evaluated while looking up //d:t, which was requested"]
        );
        assert!(reached_by_rows::<&str>(&[], true).is_empty());
        assert!(reached_by_rows::<&str>(&[], false).is_empty());
    }

    /// Every row, in the box's order and words.
    #[test]
    fn rows_come_in_the_box_order() {
        let left = LeftBehindData {
            log_path: Some("/h/failures/p/log.txt".into()),
            sandbox: Some("/h/sandbox/x (kept)".into()),
            outputs: Some("/h/failures/p/out".into()),
            fixes: Some(FixesData::NotWritten {
                reason: "--frozen checks the tree, it never writes it".into(),
                detail: Vec::new(),
                cause: Some(hcore::events::NotWrittenCause::Frozen),
            }),
            log_readable: Some(true),
            ..LeftBehindData::default()
        };
        assert_eq!(
            left_behind_rows("//p:x", &left),
            "  full log: /h/failures/p/log.txt\n\
             \x20 sandbox: /h/sandbox/x (kept)\n\
             \x20 outputs: /h/failures/p/out\n\
             \x20 fixes not written: --frozen checks the tree, it never writes it\n\
             \x20 log: heph log //p:x\n"
        );
    }

    /// Each case of the tail's rows:
    /// - a streamed tail gets the pointer, with N counted from the tail's
    ///   start and its own lines, and the address quoted as a shell word;
    /// - a tail that starts past line 1, or that `max_lines` cuts, gets the
    ///   earlier-lines row; a whole log gets none;
    /// - a streamed tail whose log `heph log` cannot open is shown.
    #[test]
    fn tail_rows_pointer_and_earlier_lines() {
        let rows =
            |text, start, streamed, max| tail_rows("//p:t", text, start, streamed, true, max);

        // No log to read, so no pointer: the streamed tail is shown.
        let r = tail_rows("//p:t", "a\nb\n", 999, true, false, 1000);
        assert_eq!(r.note.as_deref(), Some("… 998 earlier lines"));
        assert_eq!((r.shown, r.first_line), ("a\nb\n", 999));
        let r = tail_rows("//p:t", "a\nb\nc\n", 1, true, false, 2);
        assert_eq!(r.note.as_deref(), Some("… 1 earlier line"));
        assert_eq!(r.shown, "b\nc\n", "the streamed tail, cut to max_lines");
        let r = tail_rows("//p:t", "a\nb\n", 41, false, false, 1000);
        assert_eq!(r.note.as_deref(), Some("… 40 earlier lines"));
        assert_eq!(r.shown, "a\nb\n", "an unreadable log's tail is still shown");
        assert_eq!(
            rows("a", 0, false, 0).note.as_deref(),
            Some("… 1 earlier line"),
            "no line shown, start 0 read as 1"
        );

        let r = rows("a\nb\n", 999, true, 1000);
        assert_eq!(
            r.note.as_deref(),
            Some("(output not shown here: 1,000 lines · heph log //p:t)")
        );
        assert_eq!(r.shown, "", "a streamed tail shows no line of it");
        assert_eq!(
            rows("a", 1, true, 1000).note.as_deref(),
            Some("(output not shown here: 1 line · heph log //p:t)")
        );

        let r = rows("x\ny\n", 41, false, 1000);
        assert_eq!(r.note.as_deref(), Some("… 40 earlier lines"));
        assert_eq!((r.shown, r.first_line), ("x\ny\n", 41));

        let r = rows("a\nb\nc\n", 2, false, 1);
        assert_eq!(r.note.as_deref(), Some("… 3 earlier lines"));
        assert_eq!((r.shown, r.first_line), ("c\n", 4));

        let r = rows("a\nb", 2, false, 1000);
        assert_eq!(r.note.as_deref(), Some("… 1 earlier line"));

        let r = rows("a\nb\n", 1, false, 1000);
        assert_eq!(r.note, None, "the whole log is shown");
        assert_eq!((r.shown, r.first_line), ("a\nb\n", 1));

        assert_eq!(
            tail_rows("//p:a b", "a", 1, true, true, 1000)
                .note
                .as_deref(),
            Some("(output not shown here: 1 line · heph log '//p:a b')")
        );
    }

    /// The engine's answer decides `log:`; without one, the path does.
    #[test]
    fn log_row_follows_the_engine_then_the_path() {
        let path = Some("/h/log.txt".to_owned());
        let rows = |log_path: Option<String>, log_readable| {
            left_behind_rows(
                "//p:a b",
                &LeftBehindData {
                    log_path,
                    log_readable,
                    ..LeftBehindData::default()
                },
            )
        };
        assert_eq!(rows(None, Some(true)), "  log: heph log '//p:a b'\n");
        assert_eq!(rows(None, Some(false)), "  log: none kept\n");
        assert_eq!(rows(None, None), "");
        assert_eq!(
            rows(path.clone(), None),
            "  full log: /h/log.txt\n  log: heph log '//p:a b'\n"
        );
        assert_eq!(
            rows(path, Some(false)),
            "  full log: /h/log.txt\n  log: none kept\n"
        );
        let unreadable = LeftBehindData {
            log_readable: Some(false),
            ..LeftBehindData::default()
        };
        let rows =
            |log_row| left_behind_rows_in("//p:a", &unreadable, true, log_row, str::to_owned);
        assert_eq!(rows(LogRow::Show(Some("why"))), "  log: none kept (why)\n");
        assert_eq!(rows(LogRow::Omit), "");
    }
}
