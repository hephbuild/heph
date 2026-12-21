//! Markdown renderers for the GitHub Actions hook.
//!
//! Two renderers, not one, because the live comment and the final step summary
//! are different products (see `docs/GHA_REPORTING.md` §2):
//!
//! - [`render_live`] answers *pass? stuck? how long? is it mine?* for someone
//!   glancing at a PR comment on a phone. ≤8 lines, failures first, no wide
//!   tables, and it self-dates so a stale comment is distinguishable from a slow
//!   build.
//! - [`render_final`] answers *what broke and why, how long, what did cache do*
//!   for someone debugging a red build, and for an agent deciding what to do
//!   next.
//!
//! Reusing one renderer for both is what made the old summary ship a
//! "slow targets" table that was structurally near-empty: it reported
//! *currently-running* targets at the moment everything had finished.
//!
//! # Byte budgets
//!
//! Every render takes a **byte budget** and is guaranteed not to exceed it.
//! This is a correctness requirement, not tidiness: GitHub caps an issue comment
//! at 65,536 characters, and over that it answers 422 — which the old code
//! turned into a `tracing::warn!` nobody reads, leaving the comment frozen at its
//! last good body for the rest of the job. It broke exactly when the report
//! mattered most, because the thing that blew the budget was having many
//! failures.
//!
//! Row *counts* are not a budget: a failure message is
//! `format!("{e:#}")` over an anyhow chain, which is the whole cause chain on one
//! line, unbounded in width. So every variable-length field is capped in
//! characters, sections are emitted in priority order, and anything dropped says
//! so.

use crate::tally::{Counters, RootFailure, Tally};

/// GitHub's hard cap on an issue-comment body.
pub(crate) const COMMENT_LIMIT: usize = 65_536;

/// GitHub's hard cap on `$GITHUB_STEP_SUMMARY`. Rendered with headroom.
pub(crate) const SUMMARY_BUDGET: usize = 900 * 1024;

/// Budget for **one step's section** of the shared comment.
///
/// A job's comment holds two blocks — the PR's CI and its merge-queue run —
/// each with a section per heph step, all concatenated by `assemble_body`,
/// plus the headings and hidden markers. Budgeting a single section at the full
/// comment limit would let one step consume the whole body and 422 the next; an
/// eighth leaves room for three steps in each block and the markers.
pub(crate) const LIVE_SECTION_BUDGET: usize = COMMENT_LIMIT / 8;

/// Longest single failure message rendered. The full text is in the job log and
/// the JSON document; the report is an index, not a transcript.
const MAX_MSG_CHARS: usize = 200;

/// `99.9%`, or `n/a` when there is no rate.
///
/// Never `100.0%` while anything missed, nor `0.0%` while anything hit: 26,921
/// hits and 3 misses round to `100.0%`, which reads as "nothing to look at"
/// next to a misses count that says otherwise. Those clamp to `99.9%` / `0.1%`.
fn fmt_rate(rate: Option<f64>) -> String {
    rate.map_or_else(
        || "n/a".to_string(),
        |r| {
            let pct = r * 100.0;
            let shown = if r < 1.0 && pct > 99.9 {
                99.9
            } else if r > 0.0 && pct < 0.1 {
                0.1
            } else {
                pct
            };
            format!("{shown:.1}%")
        },
    )
}

/// `N hits (L local, R remote) · X% hit rate` — the one spelling of the hit
/// summary, shared by the all-cached line and the summary table's cache row
/// so a single pattern reads both.
fn fmt_hits(c: &Counters) -> String {
    format!(
        "{} hits ({} local, {} remote) · {} hit rate",
        fmt_count(c.cached()),
        fmt_count(c.local_hits()),
        fmt_count(c.remote_hits()),
        fmt_rate(c.hit_rate())
    )
}

/// Longest addr rendered inline.
const MAX_ADDR_CHARS: usize = 128;

/// Live view: sample sizes. Small on purpose — on a phone the count is the
/// signal and the rows are the illustration.
const LIVE_RUNNING_ROWS: usize = 6;
const LIVE_LOCK_ROWS: usize = 3;
const LIVE_ROOT_ROWS: usize = 5;
/// Log-tail bytes shown live, per listed root. No line cap: the engine already
/// applied `--log-lines`, and a second, smaller cap here is what left the comment
/// showing five lines that rarely reached the error. Five roots at this cap
/// would take 10 KiB, more than the 8 KiB [`LIVE_SECTION_BUDGET`]; a root whose
/// tail does not fit is still listed, without it.
const LIVE_LOG_BYTES: usize = 2 * 1024;

/// Final view: table sizes.
const FINAL_SLOWEST_ROWS: usize = 20;
const FINAL_PKG_ROWS: usize = 15;
/// Log-tail budget in the final report: generous, since the summary has ~900 KiB
/// and this is what the reader came for — but still bounded, because the tail is
/// attacker-shaped data (it is whatever the target printed).
const FINAL_LOG_BYTES: usize = 8 * 1024;

/// A `String` that will not grow past a byte budget.
///
/// Sections push into it and check the return value: a section that does not fit
/// is skipped whole rather than half-written, so the output is never a truncated
/// table row or an unterminated `<details>`.
pub(crate) struct Budgeted {
    out: String,
    budget: usize,
    truncated: bool,
}

impl Budgeted {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            out: String::new(),
            budget,
            truncated: false,
        }
    }

    /// Push if it fits. Returns whether it was written.
    fn push(&mut self, s: &str) -> bool {
        // Reserve room for the truncation notice so it can always be appended.
        const RESERVE: usize = 64;
        if self
            .out
            .len()
            .saturating_add(s.len())
            .saturating_add(RESERVE)
            > self.budget
        {
            self.truncated = true;
            return false;
        }
        self.out.push_str(s);
        true
    }

    pub(crate) fn finish(mut self) -> String {
        if self.truncated {
            self.out.push_str("\n_…output truncated to fit._\n");
        }
        self.out
    }
}

/// Truncate to at most `max` characters, on a character boundary, with an
/// ellipsis when anything was dropped.
///
/// Character-counting rather than byte-slicing is required, not stylistic: an
/// addr or an error message can contain multi-byte UTF-8, and a byte-index slice
/// through one is a panic. The workspace also denies raw string slicing for
/// exactly this reason.
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= max {
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out
}

/// Collapse a message to its first line, capped. `format!("{e:#}")` puts the
/// whole anyhow chain on one line, so this is a width cap, not a line cap.
fn one_line(msg: &str, max: usize) -> String {
    let first = msg.lines().next().unwrap_or("");
    truncate_chars(first.trim(), max)
}

pub(crate) fn addr_cell(addr: &str) -> String {
    truncate_chars(addr, MAX_ADDR_CHARS)
}

/// `58s`, `4m12s`, `1h04m`, `2d03h` — heph's one duration format
/// ([`hcore::units::human_duration`]), so the job summary reads like the TUI.
pub(crate) fn fmt_duration(ms: u64) -> String {
    hcore::units::human_duration(std::time::Duration::from_millis(ms))
}

/// `1,412` — thousands separators ([`hcore::units::thousands`]), because the
/// difference between 4117 and 41171 is not scannable at a glance and these
/// numbers are read at a glance.
fn fmt_count(n: usize) -> String {
    hcore::units::thousands(n)
}

/// Cells in the build's progress bar.
const PROGRESS_CELLS: usize = 20;
/// Cells in the upload backlog's bar: half the build's, so it reads as
/// secondary.
const UPLOAD_CELLS: usize = 10;

/// A progress bar of `cells` cells. Unicode blocks rather than an image: a
/// badge would be an external HTTP dependency inside a build report.
fn progress_bar(done: usize, total: usize, cells: usize) -> String {
    if total == 0 {
        return "░".repeat(cells);
    }
    let filled = (done.saturating_mul(cells))
        .saturating_div(total)
        .min(cells);
    let mut s = String::with_capacity(cells.saturating_mul(3));
    for i in 0..cells {
        s.push(if i < filled { '█' } else { '░' });
    }
    s
}

/// `updated 14:02:11Z`, quantized to 5-second granularity.
///
/// Quantization is what makes unchanged-body suppression possible at all: an
/// unquantized clock changes every render, so every timer tick would PATCH even
/// when nothing about the build changed.
pub(crate) fn fmt_clock(unix_ms: u64) -> String {
    let secs = (unix_ms / 1000) / 5 * 5;
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}Z")
}

/// Inputs both renderers share.
pub(crate) struct RenderCtx<'a> {
    pub heading: &'a str,
    pub now_ms: u64,
    pub slow_after_ms: u64,
    /// A link to the workflow run, when one can be built from the environment.
    pub run_url: Option<&'a str>,
}

fn counts_line(t: &Tally, c: &Counters) -> String {
    let (done, total, complete) = t.progress();
    let total_str = if complete {
        fmt_count(total)
    } else {
        format!("~{}", fmt_count(total))
    };
    format!(
        "**{} / {}** done · {} cached · {} executed · **{} failed**\n",
        fmt_count(done),
        total_str,
        fmt_count(c.cached()),
        fmt_count(c.executed),
        fmt_count(c.roots_total),
    )
}

/// Render the **live** view — the sticky PR comment while the build runs.
///
/// Ordering is most-alarming-first: failures come above the counts, because they
/// are the reason anyone opens the comment. Only *root* failures are listed;
/// collateral is a number. At 20k targets one broken leaf can block thousands of
/// targets, and rendering a row each would push the actual cause off the bottom
/// of a phone screen.
pub(crate) fn render_live(t: &Tally, ctx: &RenderCtx<'_>, budget: usize) -> String {
    let mut b = Budgeted::new(budget);
    let c = t.counters();
    let elapsed = t.elapsed_ms(ctx.now_ms);

    let status = if c.roots_total > 0 {
        // The comment's last write comes after the stream closes, through this
        // same renderer: it must not say the build is still going.
        let when = if t.is_closed() {
            format!("finished in {}", fmt_duration(elapsed))
        } else {
            format!("still running ({})", fmt_duration(elapsed))
        };
        format!(
            "## ❌ {} · **{} failed**{} · {when}\n\n",
            ctx.heading,
            fmt_count(c.roots_total),
            if c.blocked > 0 {
                format!(" (+{} blocked)", fmt_count(c.blocked))
            } else {
                String::new()
            },
        )
    } else {
        format!(
            "## {} {} · {}\n\n",
            t.status_emoji(),
            ctx.heading,
            fmt_duration(elapsed)
        )
    };
    b.push(&status);

    // Failures first.
    if c.roots_total > 0 {
        push_live_failures(&mut b, t, &c);
    }

    // The general tracking first: the counts and, while the build runs, the
    // bar under them. What lets a reader dig in (scratch contention, waits,
    // what is running) comes after.
    b.push(&counts_line(t, &c));

    // The comment's last write renders the closed tally. The bar, the
    // freshness clock, uploads, waits and what is running describe work in
    // progress and are stale the moment the build ends, failed or not.
    let open = !t.is_closed();
    if open {
        push_progress(&mut b, t, ctx);
    }

    if t.fail_fast() && c.roots_total > 0 {
        b.push(
            "\n> [!WARNING]\n> Stopped at the first failure (`--fail-fast`) — \
             remaining targets were not attempted.\n",
        );
    }

    if open {
        push_lock_waits(&mut b, t, ctx);
        push_admission_waits(&mut b, t, ctx);
        push_running_longest(&mut b, t, ctx);
    }
    push_scratch(&mut b, t);

    // Not under `--fail-fast`: the warning above says it stopped.
    if open && c.roots_total > 0 && !t.fail_fast() {
        b.push("\n_Build continues — remaining targets still running._\n");
    }

    b.finish()
}

/// The progress bar, the freshness clock and the upload backlog.
fn push_progress(b: &mut Budgeted, t: &Tally, ctx: &RenderCtx<'_>) {
    let (done, total, _) = t.progress();
    let pct = if total > 0 {
        done.saturating_mul(100).saturating_div(total)
    } else {
        0
    };
    b.push(&format!(
        "`{}` {}% · updated {}\n",
        progress_bar(done, total, PROGRESS_CELLS),
        pct,
        fmt_clock(ctx.now_ms),
    ));

    // A backlog of remote cache uploads gets its own, smaller bar: one
    // aggregate line, never per-target rows (see `Tally::uploads`). Its total
    // is the uploads queued so far, so it can move back as more are queued.
    let (uploaded, queued) = t.uploads();
    if uploaded < queued {
        b.push(&format!(
            "<sub>↑ cache uploads `{}` {} / {}</sub>\n",
            progress_bar(uploaded, queued, UPLOAD_CELLS),
            fmt_count(uploaded),
            fmt_count(queued),
        ));
    }
}

fn push_live_failures(b: &mut Budgeted, t: &Tally, c: &Counters) {
    let roots = t.roots();
    let mut alert = format!(
        "> [!CAUTION]\n> **{} root failure{}**",
        fmt_count(c.roots_total),
        if c.roots_total == 1 { "" } else { "s" }
    );
    if c.blocked > 0 {
        alert.push_str(&format!(
            " — {} targets blocked downstream",
            fmt_count(c.blocked)
        ));
    }
    alert.push_str(".\n\n");
    b.push(&alert);

    for (i, r) in roots.iter().take(LIVE_ROOT_ROWS).enumerate() {
        let dur = r
            .duration_ms
            .map(|d| format!(", after {}", fmt_duration(d)))
            .unwrap_or_default();
        let head = format!(
            "### `{}` — failed{}\n\n{}\n",
            addr_cell(r.culprit()),
            dur,
            one_line(&r.message, MAX_MSG_CHARS)
        );
        let mut tail_md = String::new();
        // Every listed root carries its log tail: the message is an index, the
        // log is what lets a reader start diagnosing from the PR. The first is
        // open; the rest are collapsed so the comment still reads on a phone.
        if let Some(tail) = live_log_tail(r) {
            let block = code_block(&tail);
            if i == 0 {
                tail_md = format!("\n{block}");
            } else {
                tail_md = format!("\n<details><summary>Log</summary>\n\n{block}\n</details>\n");
            }
        }
        let mut rest = format!("\nReproduce: `heph run {}`\n", addr_cell(&r.addr));
        if r.blocked > 0 {
            rest.push_str(&format!(
                "**{} targets blocked** — {}\n",
                fmt_count(r.blocked),
                pkg_rollup(r, 3)
            ));
        }
        rest.push('\n');
        // A root whose tail does not fit is still listed, without the tail: the
        // failure itself matters more than its log.
        if !b.push(&format!("{head}{tail_md}{rest}"))
            && (tail_md.is_empty() || !b.push(&format!("{head}{rest}")))
        {
            break;
        }
    }
    if c.roots_total > roots.len() {
        b.push(&format!(
            "…and {} more root failures.\n\n",
            fmt_count(c.roots_total.saturating_sub(roots.len()))
        ));
    }
}

/// A failing target's retained log tail, bounded for the live comment.
///
/// Shorter than the final view's tail because up to [`LIVE_ROOT_ROWS`] of them
/// share one comment section with every other heph step in the job. Bounded in
/// bytes only, like [`final_log_tail`]. Read from the failure slot as the
/// comment renders ([`RootFailure::tail`]), at most the bytes it keeps.
fn live_log_tail(r: &RootFailure) -> Option<String> {
    bounded_tail(&r.tail(LIVE_LOG_BYTES)?, LIVE_LOG_BYTES)
}

/// `text` in a fenced code block that `text` cannot close.
///
/// The tail is whatever the target printed, and it lands in a public PR comment.
/// With a fixed ```` ``` ```` fence, a log line of three backticks ends the block
/// and the rest renders as markdown: headings, links, `@` mentions. A fence one
/// backtick longer than the longest run in `text` cannot be closed from inside
/// (CommonMark: a closing fence is at least as long as the opening one).
fn code_block(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.saturating_add(1).max(3));
    format!("{fence}\n{text}\n{fence}\n")
}

/// The retained tail for the final report, bounded in bytes only: an older
/// host's tail had the user's `--log-lines` applied already, so a line cap
/// here would silently override their choice.
fn final_log_tail(r: &RootFailure) -> Option<String> {
    bounded_tail(&r.tail(FINAL_LOG_BYTES)?, FINAL_LOG_BYTES)
}

/// The last whole lines of `text`, in order, stopping before `max_bytes`.
///
/// The byte cap is load-bearing: the engine caps the tail in lines, and one line
/// of a minified bundle, a base64 blob, or a stack trace with a huge inline value
/// can be megabytes by itself. Whole lines only, so nothing is cut mid-line.
fn bounded_tail(text: &str, max_bytes: usize) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    // Walk backwards so the *end* of the log survives — that is where the error
    // is — then restore order.
    for line in text.lines().rev() {
        let cost = line.len().saturating_add(1);
        if bytes.saturating_add(cost) > max_bytes {
            break;
        }
        bytes = bytes.saturating_add(cost);
        kept.push(line);
    }
    kept.reverse();
    let out = kept.join("\n");
    (!out.trim().is_empty()).then_some(out)
}

fn pkg_rollup(r: &crate::tally::RootFailure, limit: usize) -> String {
    let mut v: Vec<(&str, usize)> = r
        .blocked_by_pkg
        .iter()
        .map(|(k, n)| (k.as_ref(), *n))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let shown: Vec<String> = v
        .iter()
        .take(limit)
        .map(|(p, n)| {
            format!(
                "`{}` ({})",
                truncate_chars(p, MAX_ADDR_CHARS),
                fmt_count(*n)
            )
        })
        .collect();
    let mut s = shown.join(", ");
    if v.len() > limit {
        s.push_str(&format!(
            ", …{} more packages",
            v.len().saturating_sub(limit)
        ));
    }
    s
}

/// Most scratch caches named in any one report section. A workspace with more
/// than a handful of distinct caches is unusual; the worst offenders sort first.
const SCRATCH_ROWS: usize = 5;

/// Which caches cost this run time.
///
/// Otherwise invisible in a report: a per-cache wait total is what tells someone
/// their `access = "exclusive"` is the bottleneck, and it is not derivable from
/// anything else in the summary.
///
/// Capped like every other list here — `Budgeted` is a fixed budget shared with
/// the failure and lock-wait sections.
fn push_scratch(b: &mut Budgeted, t: &Tally) {
    if t.scratch_disabled() {
        b.push(
            "\n> [!NOTE]\n> Ran with `--no-scratch`: scratch caches were wired up but \
             started empty, so targets using one built cold. Nothing was deleted.\n",
        );
    }

    for scratch in t.scratch_inert().into_iter().take(SCRATCH_ROWS) {
        b.push(&format!(
            "\n> [!WARNING]\n> Scratch `{scratch}` was restored at a different path than \
             it was produced at, so a path-sensitive cache is inert — present, and unused. \
             Run `heph tool scratch head {scratch}` to see what was restored.\n",
        ));
    }

    for scratch in t.scratch_dropped().into_iter().take(SCRATCH_ROWS) {
        b.push(&format!(
            "\n> [!WARNING]\n> Scratch `{scratch}` exceeded its `max_size` and was dropped \
             whole; targets using it ran cold.\n",
        ));
    }

    let waits = t.scratch_waits();
    if waits.is_empty() {
        return;
    }
    // Collapsed: something to dig into, not to read at first glance. The
    // summary carries the totals over every cache, the rows only the worst.
    let total_ms = waits
        .iter()
        .fold(0u64, |acc, (_, _, ms)| acc.saturating_add(*ms));
    b.push(&format!(
        "\n<details><summary>Scratch contention ({} cache{}, {} waited)</summary>\n\n\
         | cache | targets waiting | total wait |\n|---|--:|--:|\n",
        fmt_count(waits.len()),
        if waits.len() == 1 { "" } else { "s" },
        fmt_duration(total_ms),
    ));
    for (scratch, waiters, total_ms) in waits.into_iter().take(SCRATCH_ROWS) {
        b.push(&format!(
            "| `{scratch}` | {waiters} | {} |\n",
            fmt_duration(total_ms)
        ));
    }
    // A table ends only at a blank line: without it the next line renders as
    // one more row.
    b.push("\n</details>\n");
}

fn push_lock_waits(b: &mut Budgeted, t: &Tally, ctx: &RenderCtx<'_>) {
    let (waits, total) = t.lock_waits(ctx.now_ms, ctx.slow_after_ms, LIVE_LOCK_ROWS);
    if waits.is_empty() {
        return;
    }
    b.push(&format!(
        "\n> [!WARNING]\n> {} target{} waiting on the result lock — \
         another heph process holds it.\n\n",
        fmt_count(total),
        if total == 1 { "" } else { "s" }
    ));
    b.push("| target | held by | waiting |\n| --- | --- | --- |\n");
    for w in &waits {
        let holder = match w.holder_pid {
            Some(pid) => format!("pid {pid}"),
            None => "unknown".to_string(),
        };
        let row = format!(
            "| `{}` | {} | {} |\n",
            addr_cell(&w.addr),
            holder,
            fmt_duration(ctx.now_ms.saturating_sub(w.since_ms))
        );
        if !b.push(&row) {
            break;
        }
    }
}

/// Targets waiting for their resources to fit, as the TUI's `⧗` rows:
/// ``⧗ `//a:b` waits for cpu 4 (2 free, 41s)``. The engine announces only
/// waits past its notice threshold, so every open one is shown (up to the cap).
fn push_admission_waits(b: &mut Budgeted, t: &Tally, ctx: &RenderCtx<'_>) {
    let (waits, total) = t.admission_waits(LIVE_LOCK_ROWS);
    if waits.is_empty() {
        return;
    }
    b.push(&format!(
        "\n{} target{} waiting for resources:\n\n",
        fmt_count(total),
        if total == 1 { "" } else { "s" }
    ));
    for w in &waits {
        let row = format!("- ⧗ {}\n", w.markdown(ctx.now_ms));
        if !b.push(&row) {
            break;
        }
    }
}

fn push_running_longest(b: &mut Budgeted, t: &Tally, ctx: &RenderCtx<'_>) {
    let (rows, total) = t.running_longest(ctx.now_ms, ctx.slow_after_ms, LIVE_RUNNING_ROWS);
    if rows.is_empty() {
        return;
    }
    // The count is the honest signal; the rows are a sample. At 20k targets
    // "218 over 30s" is the fact — listing 218 is not an option.
    b.push(&format!(
        "\n<details><summary>Running longest ({} of {} over {})</summary>\n\n\
         | target | phase | for |\n| --- | --- | --- |\n",
        rows.len(),
        fmt_count(total),
        fmt_duration(ctx.slow_after_ms),
    ));
    for (addr, phase, elapsed) in &rows {
        let row = format!(
            "| `{}` | {} | {} |\n",
            addr_cell(addr),
            phase,
            fmt_duration(*elapsed)
        );
        if !b.push(&row) {
            break;
        }
    }
    b.push("\n</details>\n");
}

/// Render the **final** view — written once to `$GITHUB_STEP_SUMMARY`.
///
/// Not the live view at `t = end`: it reports what *happened* (durations, cache
/// outcome, what broke) rather than what is *happening* (currently-running
/// targets, which at close is by definition almost nothing).
pub(crate) fn render_final(t: &Tally, ctx: &RenderCtx<'_>, budget: usize) -> String {
    let mut b = Budgeted::new(budget);
    let c = t.counters();
    let elapsed = t.elapsed_ms(ctx.now_ms);
    let (_, total, _) = t.progress();

    if c.roots_total > 0 {
        b.push(&format!(
            "## ❌ {} — {} of {} targets failed in {}\n\n",
            ctx.heading,
            fmt_count(c.roots_total),
            fmt_count(total),
            fmt_duration(elapsed)
        ));
        let mut alert = format!(
            "> [!CAUTION]\n> **{} root failure{}**",
            fmt_count(c.roots_total),
            if c.roots_total == 1 { "" } else { "s" }
        );
        if c.blocked > 0 {
            alert.push_str(&format!(
                ", {} targets blocked downstream",
                fmt_count(c.blocked)
            ));
        }
        alert.push_str(".\n\n");
        b.push(&alert);
        push_final_failures(&mut b, t, &c);
    } else if c.executed == 0 && c.cached() > 0 {
        // All-cached: one line earns the whole report.
        b.push(&format!(
            "## ✅ {} — {} · {}/{} targets, nothing executed\n\n",
            ctx.heading,
            fmt_duration(elapsed),
            fmt_count(c.cached()),
            fmt_count(total)
        ));
        // The same text as the table row's start, so one parse reads both.
        b.push(&format!("{}\n", fmt_hits(&c)));
        return b.finish();
    } else {
        b.push(&format!(
            "## ✅ {} — {}\n\n",
            ctx.heading,
            fmt_duration(elapsed)
        ));
    }

    push_summary_table(&mut b, t, &c);
    push_zero_hit_diagnosis(&mut b, t, &c);
    // On the final summary as well as the live comment: the job summary is what
    // people actually read after the fact, and "why was this slow?" is a
    // question asked at the end, not during.
    push_scratch(&mut b, t);
    push_slowest(&mut b, t);
    push_miss_rollup(&mut b, t, &c);

    if let Some(url) = ctx.run_url {
        b.push(&format!("\n[Full log]({url})\n"));
    }
    b.finish()
}

fn push_summary_table(b: &mut Budgeted, t: &Tally, c: &Counters) {
    let (done, total, _) = t.progress();
    let mut s = String::from("| | |\n| --- | --- |\n");
    s.push_str(&format!(
        "| targets | {} matched · {} ok · {} failed |\n",
        fmt_count(total),
        fmt_count(done.saturating_sub(c.roots_total.min(done))),
        fmt_count(c.roots_total)
    ));
    match c.hit_rate() {
        Some(_) => {
            // A rebuilt hit is a miss, but it points at cache health rather
            // than at changed inputs, so it is called out when there is one.
            let rebuilt = match c.rebuilt() {
                0 => String::new(),
                n => format!(", {} of them rebuilt after a hit", fmt_count(n)),
            };
            s.push_str(&format!(
                "| cache | **{}** · {} misses{rebuilt} |\n",
                fmt_hits(c),
                fmt_count(c.misses())
            ));
        }
        // Never render "0%" for a cache that was never consulted.
        None => s.push_str("| cache | not consulted |\n"),
    }
    s.push_str(&format!(
        "| executed | {} targets |\n",
        fmt_count(c.executed)
    ));
    if c.blocked > 0 {
        s.push_str(&format!(
            "| blocked | {} targets downstream of a failure |\n",
            fmt_count(c.blocked)
        ));
    }
    s.push('\n');
    b.push(&s);
}

/// The "why did I get no cache hits" sentence.
///
/// Deliberately prose naming the dominant cause rather than a number: `0 cached`
/// sends someone to Slack. The precise reason needs `MissReason` on the miss
/// events (`docs/GHA_REPORTING.md` §7.2); until then this says what *is* known
/// and points at the command that answers the rest.
fn push_zero_hit_diagnosis(b: &mut Budgeted, t: &Tally, c: &Counters) {
    if c.cached() > 0 || c.misses() == 0 {
        return;
    }
    // Under `--no-scratch` a total miss is the *requested* outcome, not a
    // symptom. Sending someone to `inspect hashin` for it would be a wild goose
    // chase — the flag implies a rebuild, so nothing consulted the cache.
    if t.scratch_disabled() {
        b.push(&format!(
            "\n> [!NOTE]\n> **0 of {} targets hit cache** — this run used \
             `--no-scratch`, which rebuilds every target it touches. Expected.\n\n",
            fmt_count(c.misses())
        ));
        return;
    }
    b.push(&format!(
        "\n> [!WARNING]\n> **0 of {} targets hit cache.** Every consulted target missed.\n\
         > Inspect one to see what changed: `heph inspect hashin <target>`\n\n",
        fmt_count(c.misses())
    ));
}

fn push_final_failures(b: &mut Budgeted, t: &Tally, c: &Counters) {
    for r in t.roots() {
        let mut s = format!("### `{}`\n\n", addr_cell(r.culprit()));
        // A target that failed before it started executing has neither. Omit the
        // line rather than rendering a lone `unknown`.
        let mut meta: Vec<String> = Vec::new();
        if let Some(d) = r.driver.as_deref() {
            meta.push(format!("`{d}`"));
        }
        if let Some(d) = r.duration_ms {
            meta.push(format!("executed {}", fmt_duration(d)));
        }
        if let Some(status) = r.exit_status.as_deref() {
            meta.push(truncate_chars(status, 64));
        }
        if !meta.is_empty() {
            s.push_str(&format!("{}\n\n", meta.join(" · ")));
        }
        s.push_str(&format!("{}\n\n", one_line(&r.message, MAX_MSG_CHARS)));
        // The log tail is the whole product of a failure report — the message is
        // an index, this is what actually says what went wrong. Bounded in bytes:
        // one line of a minified bundle can be megabytes on its own.
        if let Some(tail) = final_log_tail(r) {
            s.push_str(&code_block(&tail));
            s.push('\n');
        }
        s.push_str(&format!("Reproduce: `heph run {}`\n", addr_cell(&r.addr)));
        if r.blocked > 0 {
            s.push_str(&format!(
                "\n**{} targets blocked downstream** — {}\n",
                fmt_count(r.blocked),
                pkg_rollup(r, 5)
            ));
        }
        s.push('\n');
        if !b.push(&s) {
            break;
        }
    }
    let shown = t.roots().len();
    if c.roots_total > shown {
        b.push(&format!(
            "…and {} more root failures.\n\n",
            fmt_count(c.roots_total.saturating_sub(shown))
        ));
    }
}

fn push_slowest(b: &mut Budgeted, t: &Tally) {
    let slowest = t.slowest();
    if slowest.is_empty() {
        return;
    }
    b.push(&format!(
        "<details><summary>Slowest {} executed targets</summary>\n\n\
         | target | driver | duration |\n| --- | --- | --- |\n",
        slowest.len().min(FINAL_SLOWEST_ROWS)
    ));
    for cmp in slowest.iter().take(FINAL_SLOWEST_ROWS) {
        let row = format!(
            "| `{}` | {} | {} |\n",
            addr_cell(&cmp.addr),
            cmp.driver.as_deref().unwrap_or("—"),
            fmt_duration(cmp.duration_ms)
        );
        if !b.push(&row) {
            break;
        }
    }
    b.push("\n</details>\n\n");
}

fn push_miss_rollup(b: &mut Budgeted, t: &Tally, c: &Counters) {
    let (rows, total_pkgs) = t.misses_by_package(FINAL_PKG_ROWS);
    if rows.is_empty() {
        return;
    }
    // At 20k targets a per-target miss list is unreadable, and the interesting
    // fact — that the misses are concentrated in a couple of packages — only
    // exists at the package level.
    b.push(&format!(
        "<details><summary>Cache misses by package ({} across {} packages)</summary>\n\n\
         | package | misses |\n| --- | --- |\n",
        fmt_count(c.misses()),
        fmt_count(total_pkgs)
    ));
    for (pkg, n) in &rows {
        let row = format!("| `{}` | {} |\n", addr_cell(pkg), fmt_count(*n));
        if !b.push(&row) {
            break;
        }
    }
    if total_pkgs > rows.len() {
        b.push(&format!(
            "\n_…and {} more packages._\n",
            fmt_count(total_pkgs.saturating_sub(rows.len()))
        ));
    }
    b.push("\n</details>\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::events::{BuildEvent, BuildEventKind, CacheCounts, CacheHitKind, CacheOutcomeKind};

    fn outcome(addr: impl Into<String>, outcome: CacheOutcomeKind) -> BuildEventKind {
        BuildEventKind::CacheOutcome {
            addr: addr.into(),
            outcome,
            reason: None,
            stale_host_path: None,
        }
    }

    fn ev(at: u64, kind: BuildEventKind) -> BuildEvent {
        BuildEvent {
            fetch: None,
            at_unix_ms: at,
            kind,
        }
    }

    fn ctx<'a>(heading: &'a str, now_ms: u64) -> RenderCtx<'a> {
        RenderCtx {
            heading,
            now_ms,
            slow_after_ms: 30_000,
            run_url: None,
        }
    }

    /// A build with `matched` top-level targets, `failing` root failures, and
    /// `blocked` collateral failures under the first root.
    fn build(matched: usize, failing: usize, blocked: usize) -> Tally {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 64,
                fail_fast: false,
                scratch_disabled: false,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: (0..matched)
                    .map(|i| format!("//pkg{}:t{i}", i % 50))
                    .collect(),
                complete: true,
            },
        ));
        for i in 0..failing {
            t.apply(&ev(
                1_000,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//root{i}:broken")),
                    error: Some("target failed".into()),
                    upstream_of: None,
                    exit_status: Some("exit status: 1".into()),
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        for i in 0..blocked {
            t.apply(&ev(
                2_000,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//services/api:t{i}")),
                    error: Some("dependency failed".into()),
                    upstream_of: Some("//root0:broken".into()),
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        t
    }

    #[test]
    fn live_view_at_20k_targets_stays_small() {
        // The whole point of the live view: it must be readable on a phone
        // regardless of graph size.
        let mut t = build(20_000, 0, 0);
        for i in 0..500 {
            t.apply(&ev(
                0,
                BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: format!("//pkg{}:running{i}", i % 50),
                    driver: "exec".into(),
                    cache: false,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                },
            ));
        }
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(
            md.len() < 2_000,
            "live view stays small: {} bytes",
            md.len()
        );
        assert!(md.contains("20,000"), "total shown with separators: {md}");
        assert!(
            md.contains("of 500 over 30s"),
            "honest count, sampled rows: {md}"
        );
        assert_eq!(
            md.matches("| `//pkg").count(),
            LIVE_RUNNING_ROWS,
            "running rows capped: {md}"
        );
    }

    #[test]
    fn live_view_puts_failures_above_the_counts() {
        let t = build(20_000, 2, 4_117);
        let md = render_live(&t, &ctx("heph run //...", 120_000), COMMENT_LIMIT);
        let alert = md.find("[!CAUTION]").expect("alert present");
        let counts = md.find("done ·").expect("counts present");
        assert!(alert < counts, "failures come first: {md}");
        assert!(md.contains("**2 failed** (+4,117 blocked)"), "{md}");
    }

    #[test]
    fn a_huge_collateral_cone_renders_no_per_target_rows() {
        // One broken leaf under 4,117 dependents. The old renderer produced a row
        // per failure; this must produce two root sections and a count.
        let t = build(20_000, 2, 4_117);
        let md = render_live(&t, &ctx("heph run //...", 120_000), COMMENT_LIMIT);
        assert!(
            !md.contains("dependency failed"),
            "collateral is never listed: {md}"
        );
        assert_eq!(md.matches("### `//root").count(), 2, "two roots: {md}");
        assert!(
            md.contains("**4,109 targets blocked**") || md.contains("4,117 blocked"),
            "collateral counted: {md}"
        );
        assert!(
            md.contains("`//services/api`"),
            "blocked rolled up by package: {md}"
        );
    }

    #[test]
    fn budget_is_never_exceeded_by_pathological_failures() {
        // 200 roots, each with a 4 KB single-line message — the case that froze
        // the old comment at a silent 422.
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: vec!["//a:x".into()],
                complete: true,
            },
        ));
        let huge = "x".repeat(4096);
        for i in 0..200 {
            t.apply(&ev(
                1_000,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//pkg{i}:broken")),
                    error: Some(format!("execute failed: {huge}")),
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        t.set_closed();

        for budget in [COMMENT_LIMIT, 4_096, 512] {
            let live = render_live(&t, &ctx("heph run //...", 9_000), budget);
            assert!(
                live.len() <= budget,
                "live over budget {budget}: {}",
                live.len()
            );
            let fin = render_final(&t, &ctx("heph run //...", 9_000), budget);
            assert!(
                fin.len() <= budget,
                "final over budget {budget}: {}",
                fin.len()
            );
        }
    }

    #[test]
    fn an_unbounded_message_is_capped_in_width() {
        let mut t = Tally::default();
        t.apply(&ev(
            1_000,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//a:x"),
                // `format!("{e:#}")` puts the whole chain on ONE line, so a line
                // cap alone would not bound this.
                error: Some("y".repeat(10_000)),
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 9_000), COMMENT_LIMIT);
        assert!(md.len() < 1_500, "width-capped: {} bytes", md.len());
        assert!(md.contains('…'), "truncation is visible: {md}");
    }

    #[test]
    fn multibyte_messages_and_addrs_do_not_panic() {
        let mut t = Tally::default();
        t.apply(&ev(
            1_000,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr(&format!(
                    "//パッケージ:{}",
                    "名前".repeat(200)
                )),
                error: Some("エラー".repeat(500)),
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 9_000), COMMENT_LIMIT);
        assert!(md.contains("//パッケージ"), "rendered: {md}");
    }

    #[test]
    fn truncation_is_always_announced() {
        let t = build(20_000, 50, 10_000);
        let md = render_final(&t, &ctx("heph run //...", 120_000), 700);
        assert!(md.len() <= 700);
        assert!(
            md.contains("truncated"),
            "silent truncation is the same bug class as the silent 422: {md}"
        );
    }

    #[test]
    fn all_cached_final_is_one_line() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: (0..20_000).map(|i| format!("//pkg:t{i}")).collect(),
                complete: true,
            },
        ));
        for i in 0..20_000 {
            t.apply(&ev(
                1,
                outcome(format!("//pkg:t{i}"), CacheOutcomeKind::LocalHit),
            ));
            t.apply(&ev(
                2,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//pkg:t{i}")),
                    error: None,
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        t.set_closed();
        let md = render_final(&t, &ctx("heph run //...", 41_000), SUMMARY_BUDGET);
        assert!(md.contains("nothing executed"), "{md}");
        assert!(
            md.contains("20,000 hits (20,000 local, 0 remote) · 100.0% hit rate"),
            "the all-cached line carries the rate too: {md}"
        );
        assert!(md.len() < 300, "one line, not a wall: {} bytes", md.len());
    }

    #[test]
    fn final_view_reports_what_happened_not_what_is_running() {
        // The old renderer showed *currently running* targets in the final
        // summary, which at close is by definition almost empty.
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: vec!["//a:slow".into()],
                complete: true,
            },
        ));
        t.apply(&ev(
            0,
            BuildEventKind::ExecuteStart {
                output_groups: Vec::new(),
                log_not_streamed: false,
                addr: "//a:slow".into(),
                driver: "exec".into(),
                cache: false,
                declared: None,
                reserved: None,
                queued_ms: None,
                admitted: None,
            },
        ));
        t.apply(&ev(0, outcome("//a:slow", CacheOutcomeKind::Miss)));
        t.apply(&ev(
            252_000,
            BuildEventKind::ExecuteEnd {
                addr: "//a:slow".into(),
                error: None,
            },
        ));
        t.apply(&ev(
            252_000,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//a:slow"),
                error: None,
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        t.set_closed();

        let md = render_final(&t, &ctx("heph run //...", 999_000), SUMMARY_BUDGET);
        assert!(md.contains("Slowest"), "durations reported: {md}");
        assert!(md.contains("4m12s"), "the actual duration: {md}");
        assert!(
            !md.contains("Running longest"),
            "no live-state section in the final view: {md}"
        );
        assert!(md.contains("Cache misses by package"), "rollup: {md}");
    }

    #[test]
    fn zero_hit_rate_is_diagnosed_not_just_reported() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: vec!["//a:x".into()],
                complete: true,
            },
        ));
        for i in 0..500 {
            t.apply(&ev(
                0,
                outcome(format!("//pkg:t{i}"), CacheOutcomeKind::Miss),
            ));
        }
        t.set_closed();
        let md = render_final(&t, &ctx("heph run //...", 9_000), SUMMARY_BUDGET);
        assert!(md.contains("0 of 500 targets hit cache"), "{md}");
        assert!(
            md.contains("heph inspect hashin"),
            "points at the next command: {md}"
        );
    }

    #[test]
    fn cache_never_consulted_does_not_render_zero_percent() {
        let mut t = Tally::default();
        t.apply(&ev(
            0,
            BuildEventKind::Matched {
                addrs: vec!["//a:x".into()],
                complete: true,
            },
        ));
        t.apply(&ev(
            5,
            BuildEventKind::ResultEnd {
                failure: None,
                duplicate: false,
                upstream_file: None,
                path: Vec::new(),
                left_behind: None,
                cancelled: false,
                timed_out: None,
                addr: hcore::events::test_support::addr("//a:x"),
                error: None,
                upstream_of: None,
                exit_status: None,
                exit_code: None,
                log_tail: None,
            },
        ));
        t.set_closed();
        let md = render_final(&t, &ctx("heph run //...", 9_000), SUMMARY_BUDGET);
        assert!(md.contains("not consulted"), "{md}");
        assert!(!md.contains("0.0% hit rate"), "0% would be a lie: {md}");
    }

    #[test]
    fn background_uploads_render_as_one_aggregate_line() {
        let mut t = build(20_000, 0, 0);
        for i in 0..5_000 {
            t.apply(&ev(
                0,
                BuildEventKind::RemoteCacheWriteStart {
                    addr: format!("//pkg:t{i}"),
                },
            ));
        }
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(
            md.contains("<sub>↑ cache uploads `░░░░░░░░░░` 0 / 5,000</sub>\n"),
            "{md}"
        );
        assert!(!md.contains("pkg:t"), "never per-target rows: {md}");

        for i in 0..1_250 {
            t.apply(&ev(
                1,
                BuildEventKind::RemoteCacheWriteEnd {
                    addr: format!("//pkg:t{i}"),
                    error: None,
                },
            ));
        }
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(md.contains("`██░░░░░░░░` 1,250 / 5,000</sub>"), "{md}");

        for i in 1_250..5_000 {
            t.apply(&ev(
                2,
                BuildEventKind::RemoteCacheWriteEnd {
                    addr: format!("//pkg:t{i}"),
                    error: None,
                },
            ));
        }
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(!md.contains("cache uploads"), "no backlog, no bar: {md}");
    }

    #[test]
    fn lock_waits_are_surfaced_with_their_holder() {
        let mut t = build(100, 0, 0);
        t.apply(&ev(
            0,
            BuildEventKind::ResultLockWaitStart {
                addr: "//a:x".into(),
                holder_pid: Some(4412),
                in_use_by_readers: false,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(md.contains("waiting on the result lock"), "{md}");
        assert!(md.contains("pid 4412"), "{md}");
    }

    #[test]
    fn admission_waits_are_surfaced_as_wait_rows() {
        let mut t = build(100, 0, 0);
        t.apply(&ev(
            559_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//a:b".into(),
                pool: "cpu".into(),
                need: 4_000_000,
                free: 2_000_000,
                ahead: 6,
                removals_pending: None,
                yielding_to: None,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(md.contains("1 target waiting for resources"), "{md}");
        assert!(
            md.contains("- ⧗ `//a:b` waits for cpu 4 (2 free, 41s)\n"),
            "{md}"
        );
        t.apply(&ev(
            600_000,
            BuildEventKind::AdmissionWaitEnd {
                addr: "//a:b".into(),
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(!md.contains("waiting for resources"), "{md}");
    }

    /// The live comment drops a wait once its target executes, even if the
    /// `AdmissionWaitEnd` never arrived.
    #[test]
    fn admission_wait_leaves_the_live_comment_when_the_target_executes() {
        let mut t = build(100, 0, 0);
        t.apply(&ev(
            559_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//a:b".into(),
                pool: "cpu".into(),
                need: 4_000_000,
                free: 2_000_000,
                ahead: 6,
                removals_pending: None,
                yielding_to: None,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(
            md.contains("- ⧗ `//a:b` waits for cpu 4 (2 free, 41s)\n"),
            "{md}"
        );
        t.apply(&ev(
            600_000,
            BuildEventKind::ExecuteStart {
                output_groups: Vec::new(),
                log_not_streamed: false,
                addr: "//a:b".into(),
                driver: "exec".into(),
                cache: true,
                declared: None,
                reserved: None,
                queued_ms: None,
                admitted: None,
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 600_000), COMMENT_LIMIT);
        assert!(!md.contains("waiting for resources"), "{md}");
        assert!(!md.contains('⧗'), "{md}");
    }

    #[test]
    fn clock_is_quantized_so_suppression_can_fire() {
        // An unquantized clock changes on every render, so every tick would PATCH
        // even when nothing about the build changed.
        assert_eq!(fmt_clock(1_000 * (14 * 3600 + 2 * 60 + 11)), "14:02:10Z");
        assert_eq!(fmt_clock(1_000 * (14 * 3600 + 2 * 60 + 14)), "14:02:10Z");
        assert_eq!(fmt_clock(1_000 * (14 * 3600 + 2 * 60 + 15)), "14:02:15Z");
    }

    #[test]
    fn duration_and_count_formatting() {
        assert_eq!(fmt_duration(8_200), "8s");
        assert_eq!(fmt_duration(252_000), "4m12s");
        assert_eq!(fmt_duration(3_930_000), "1h05m");
        // Past a day it rolls into days, as everywhere else in heph — not `25h00m`.
        assert_eq!(fmt_duration(90_000_000), "1d01h");
        assert_eq!(fmt_count(4_117), "4,117");
        assert_eq!(fmt_count(20_140), "20,140");
        assert_eq!(fmt_count(7), "7");
    }

    #[test]
    fn fail_fast_mode_is_disclosed() {
        // Otherwise a one-failure report reads as "one thing is broken" when the
        // truth is "we stopped looking".
        //
        // The mode comes off the event stream, not from argv: the hook is handed
        // what it needs rather than discovering it, and an argv scan would
        // false-positive on a flag *value* like `--define X=--ff`.
        let mut t = build(20_000, 1, 0);
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 64,
                fail_fast: true,
                scratch_disabled: false,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        let md = render_live(&t, &ctx("heph run //...", 9_000), COMMENT_LIMIT);
        assert!(md.contains("Stopped at the first failure"), "{md}");
        assert!(
            !md.contains("Build continues"),
            "it stopped; it must not also say it continues: {md}"
        );

        // And absent by default, so a keep-going build is not mislabelled.
        let plain = build(20_000, 1, 0);
        let md = render_live(&plain, &ctx("heph run //...", 9_000), COMMENT_LIMIT);
        assert!(!md.contains("Stopped at the first failure"), "{md}");
        assert!(md.contains("Build continues"), "{md}");
    }

    /// A tally with `n` root failures, root `i` carrying `tail(i)` as its log.
    fn roots_with_tails(n: usize, tail: impl Fn(usize) -> String) -> Tally {
        let mut t = build(100, 0, 0);
        for i in 0..n {
            t.apply(&ev(
                1_000,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//root{i}:broken")),
                    error: Some("target failed".into()),
                    upstream_of: None,
                    exit_status: Some("exit status: 1".into()),
                    exit_code: None,
                    log_tail: Some(hcore::events::LogTailData {
                        text: tail(i),
                        start_line: 1,
                        streamed: false,
                    }),
                },
            ));
        }
        t
    }

    #[test]
    fn live_comment_shows_every_listed_roots_log() {
        // The comment is where a reviewer starts diagnosing. Before, only the
        // first root carried a tail, and only its last five lines: the second
        // root's error was a click into the job log away.
        let t = roots_with_tails(3, |i| {
            (0..10)
                .map(|l| format!("root{i} line{l}"))
                .collect::<Vec<_>>()
                .join("\n")
        });
        let md = render_live(&t, &ctx("heph run //...", 9_000), LIVE_SECTION_BUDGET);
        for i in 0..3 {
            // All ten retained lines: `--log-lines` already chose how many.
            assert!(md.contains(&format!("root{i} line0")), "root{i} head: {md}");
            assert!(md.contains(&format!("root{i} line9")), "root{i} end: {md}");
        }
        // The first is open; the others collapse, so the comment reads on a phone.
        let first = md.find("root0 line0").expect("first tail");
        assert!(
            !md.get(..first).unwrap_or_default().contains("<details>"),
            "first root's log is open: {md}"
        );
        assert_eq!(
            md.matches("<details><summary>Log</summary>").count(),
            2,
            "later roots' logs are collapsed: {md}"
        );
    }

    #[test]
    fn a_log_cannot_close_its_code_block() {
        // The tail is whatever the target printed, rendered into a public PR
        // comment. A line of backticks must not end the block and turn the rest
        // of the log into markdown.
        let hostile = "ok\n```\n# not a heading @someone\n````\nend".to_string();
        let t = roots_with_tails(1, |_| hostile.clone());
        for md in [
            render_live(&t, &ctx("heph run //...", 9_000), LIVE_SECTION_BUDGET),
            render_final(&t, &ctx("heph run //...", 9_000), SUMMARY_BUDGET),
        ] {
            let at = md.find(&hostile).expect("tail rendered verbatim");
            let open = md
                .get(..at)
                .unwrap_or_default()
                .lines()
                .last()
                .unwrap_or_default();
            assert_eq!(open, "`````", "fence longer than any run in the log: {md}");
            let after = md
                .get(at.saturating_add(hostile.len())..)
                .unwrap_or_default();
            assert!(
                after.starts_with("\n`````\n"),
                "closed by the same fence: {md}"
            );
        }
    }

    #[test]
    fn a_root_whose_log_does_not_fit_is_still_listed() {
        // Five roots at the live byte cap fill most of a section; under a tight
        // budget the logs give way, never the failures themselves.
        let t = roots_with_tails(5, |i| {
            (0..400)
                .map(|l| format!("root{i} {l:>40}"))
                .collect::<Vec<_>>()
                .join("\n")
        });
        let budget = 6 * 1024;
        let md = render_live(&t, &ctx("heph run //...", 9_000), budget);
        assert!(md.len() <= budget, "budget held: {}", md.len());
        for i in 0..5 {
            assert!(
                md.contains(&format!("`//root{i}:broken`")),
                "root{i} listed: {md}"
            );
        }
        assert!(md.contains("root0 "), "the first root's log fits: {md}");
    }

    #[test]
    fn the_closed_comment_keeps_the_logs() {
        // The comment is re-rendered once more when the build ends; that last
        // body is the one people read, and it must still carry the logs.
        let mut t = roots_with_tails(2, |i| format!("error in root{i}"));
        t.set_closed();
        let md = render_live(&t, &ctx("heph run //...", 9_000), LIVE_SECTION_BUDGET);
        assert!(
            md.contains("error in root0") && md.contains("error in root1"),
            "{md}"
        );
    }

    #[test]
    fn a_closed_build_drops_everything_that_describes_work_in_progress() {
        // The comment's last write renders the live view of a closed tally. A
        // failure used to keep "still running" in it forever, and the progress
        // bar, the freshness clock, the upload backlog and the running rows
        // stayed whether the build failed or not.
        let in_progress = [
            "still running",
            "Build continues",
            "% · ",
            "updated ",
            "cache uploads",
            "Running longest",
            "slow:running",
        ];
        for failing in [0, 1] {
            let mut t = build(100, failing, 0);
            t.apply(&ev(
                0,
                BuildEventKind::RemoteCacheWriteStart {
                    addr: "//up:loading".into(),
                },
            ));
            t.apply(&ev(
                0,
                BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: "//slow:running".into(),
                    driver: "exec".into(),
                    cache: false,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                },
            ));
            let open = render_live(&t, &ctx("heph run //...", 600_000), LIVE_SECTION_BUDGET);
            assert!(open.contains("updated "), "{open}");
            assert!(open.contains("cache uploads"), "{open}");
            assert!(open.contains("slow:running"), "{open}");
            t.set_closed();
            let md = render_live(&t, &ctx("heph run //...", 600_000), LIVE_SECTION_BUDGET);
            for gone in in_progress {
                assert!(!md.contains(gone), "{gone:?} with {failing} failing: {md}");
            }
            // What happened stays.
            assert!(md.contains("done ·"), "{md}");
            if failing > 0 {
                assert!(md.contains("· finished in "), "{md}");
                assert!(md.contains("//root0:broken"), "{md}");
            } else {
                assert!(md.starts_with("## ✅"), "{md}");
            }
        }
    }

    /// Prints the rendered views for eyeballing against the mockups in
    /// `docs/GHA_REPORTING.md`. Ignored: it asserts nothing, it is a way to look
    /// at the output.
    ///
    /// `cargo test -p plugin-gh preview -- --ignored --nocapture`
    #[test]
    #[ignore = "prints output for human review; asserts nothing"]
    fn preview() {
        let mut t = build(20_000, 0, 0);
        for i in 0..218 {
            t.apply(&ev(
                i,
                BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: format!("//services/api:image{i}"),
                    driver: "exec".into(),
                    cache: false,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                },
            ));
        }
        for i in 0..8_412 {
            t.apply(&ev(
                1,
                outcome(format!("//pkg{}:t{i}", i % 50), CacheOutcomeKind::LocalHit),
            ));
            t.apply(&ev(
                2,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("//pkg{}:t{i}", i % 50)),
                    error: None,
                    upstream_of: None,
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 64,
                fail_fast: false,
                scratch_disabled: false,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        for i in 0..6_998 {
            t.apply(&ev(
                3,
                BuildEventKind::RemoteCacheWriteStart {
                    addr: format!("//up:t{i}"),
                },
            ));
        }
        for i in 0..1_203 {
            t.apply(&ev(
                4,
                BuildEventKind::RemoteCacheWriteEnd {
                    addr: format!("//up:t{i}"),
                    error: None,
                },
            ));
        }
        t.apply(&ev(
            5,
            BuildEventKind::ScratchLockWaitStart {
                addr: "//mgmt/fuse:node_modules".into(),
                scratch: "//mgmt/fuse/txlinker:_node_modules_npm_cache".into(),
                access: "exclusive".into(),
                holder_pid: None,
            },
        ));
        t.apply(&ev(
            894_005,
            BuildEventKind::ScratchLockWaitEnd {
                addr: "//mgmt/fuse:node_modules".into(),
                scratch: "//mgmt/fuse/txlinker:_node_modules_npm_cache".into(),
            },
        ));
        t.apply(&ev(
            341_000,
            BuildEventKind::AdmissionWaitStart {
                addr: "//mgmt/go/@heph/go/thirdparty/github.com/spf13/pflag@v1.0.10:_golist".into(),
                pool: "cpu".into(),
                need: 1_000_000,
                free: 0,
                ahead: 6,
                removals_pending: None,
                yielding_to: None,
            },
        ));
        println!("\n===== LIVE, healthy =====\n");
        println!(
            "{}",
            render_live(
                &t,
                &ctx(
                    "heph run -e `label(format-check) || label(lint-check) || label(test)`",
                    374_000
                ),
                COMMENT_LIMIT
            )
        );

        let t2 = build(20_000, 2, 4_117);
        println!("\n===== LIVE, cone expanding =====\n");
        println!(
            "{}",
            render_live(&t2, &ctx("run //...", 182_000), COMMENT_LIMIT)
        );

        let mut t3 = build(20_000, 2, 4_117);
        t3.set_closed();
        println!("\n===== FINAL, failed =====\n");
        println!(
            "{}",
            render_final(&t3, &ctx("run //...", 468_000), SUMMARY_BUDGET)
        );
    }

    /// The contention table reaches the **final** summary, not just the live
    /// comment. The job summary is what people read after the job is over, and
    /// "why was this slow?" is an after-the-fact question.
    #[test]
    fn the_final_summary_reports_scratch_contention() {
        let mut t = build(2, 0, 0);
        t.apply(&ev(
            0,
            BuildEventKind::ScratchLockWaitStart {
                addr: "//a:z".into(),
                scratch: "//build:gocache".into(),
                access: "exclusive".into(),
                holder_pid: None,
            },
        ));
        t.apply(&ev(
            9_000,
            BuildEventKind::ScratchLockWaitEnd {
                addr: "//a:z".into(),
                scratch: "//build:gocache".into(),
            },
        ));

        let out = render_final(&t, &ctx("Build", 60_000), 100_000);
        assert!(
            out.contains("Scratch contention") && out.contains("| `//build:gocache` | 1 |"),
            "the contention table must render: {out}",
        );
        assert_tables_closed(&out);
    }

    /// Every markdown table is followed by a blank line. A table ends only at
    /// one, so whatever line comes next otherwise renders as an extra row.
    fn assert_tables_closed(md: &str) {
        let lines: Vec<&str> = md.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let next = lines.get(i.saturating_add(1)).copied().unwrap_or("");
            assert!(
                !line.starts_with('|') || next.is_empty() || next.starts_with('|'),
                "the line after a table row would render as a row: {next:?}\n{md}",
            );
        }
    }

    /// The general tracking reads first: the progress bar sits right under
    /// the counts, and scratch contention, something to dig into, comes after
    /// it, collapsed. No line after its table renders as a row of it.
    #[test]
    fn scratch_contention_is_collapsed_below_the_progress_bar() {
        let mut t = build(2, 0, 0);
        t.apply(&ev(
            0,
            BuildEventKind::ScratchLockWaitStart {
                addr: "//a:z".into(),
                scratch: "//build:gocache".into(),
                access: "exclusive".into(),
                holder_pid: None,
            },
        ));
        t.apply(&ev(
            9_000,
            BuildEventKind::ScratchLockWaitEnd {
                addr: "//a:z".into(),
                scratch: "//build:gocache".into(),
            },
        ));

        let out = render_live(&t, &ctx("Build", 60_000), 100_000);
        assert!(out.contains("| `//build:gocache` | 1 |"), "{out}");
        assert!(
            out.contains("<details><summary>Scratch contention (1 cache, 9s waited)</summary>"),
            "collapsed, with its totals: {out}"
        );
        let lines: Vec<&str> = out.lines().collect();
        let counts = lines
            .iter()
            .position(|l| l.contains("done ·"))
            .expect("counts");
        let next = lines.get(counts.saturating_add(1)).copied().unwrap_or("");
        assert!(
            next.contains("% · updated "),
            "the bar is right under the counts: {out}"
        );
        let scratch = lines
            .iter()
            .position(|l| l.contains("Scratch contention"))
            .expect("scratch");
        assert!(counts.saturating_add(1) < scratch, "{out}");
        assert_tables_closed(&out);
    }

    /// A run with no contention says nothing about scratch at all.
    #[test]
    fn an_uncontended_run_reports_no_scratch_section() {
        let t = build(2, 0, 0);
        let out = render_final(&t, &ctx("Build", 60_000), 100_000);
        assert!(!out.contains("Scratch contention"), "{out}");
    }

    /// The scratch notes reach the **final** summary, not just the live comment.
    #[test]
    fn the_final_summary_reports_an_inert_cache() {
        let mut t = build(2, 0, 0);
        t.apply(&ev(
            0,
            BuildEventKind::ScratchPrepareEnd {
                addr: "//a:x".into(),
                scratch: "//build:gocache".into(),
                outcome: "pulled".into(),
                bytes: 10,
                path_mismatch: true,
                error: None,
            },
        ));
        t.apply(&ev(
            0,
            BuildEventKind::ScratchPrepareEnd {
                addr: "//a:y".into(),
                scratch: "//build:gomodcache".into(),
                outcome: "dropped_over_max".into(),
                bytes: 0,
                path_mismatch: false,
                error: None,
            },
        ));
        let out = render_final(&t, &ctx("Build", 60_000), 100_000);
        assert!(
            out.contains("heph tool scratch head //build:gocache"),
            "an inert cache must name the command that explains it: {out}",
        );
        assert!(
            out.contains("//build:gomodcache") && out.contains("max_size"),
            "a dropped cache must be reported: {out}",
        );
    }

    /// A total cache miss under `--no-scratch` is the requested outcome, not a
    /// symptom. Sending someone to `inspect hashin` for it is a wild goose
    /// chase: the flag implies a rebuild, so nothing consulted the cache.
    #[test]
    fn a_zero_hit_audit_run_is_explained_rather_than_flagged() {
        let mut t = build(1, 0, 0);
        t.apply(&ev(
            0,
            BuildEventKind::RequestConfig {
                max_workers: 64,
                fail_fast: false,
                scratch_disabled: true,
                resources: Default::default(),
                units: Default::default(),
            },
        ));
        t.apply(&ev(0, outcome("//a:x", CacheOutcomeKind::Miss)));

        let out = render_final(&t, &ctx("Build", 60_000), 100_000);
        assert!(
            out.contains("--no-scratch"),
            "the run must explain itself: {out}"
        );
        assert!(
            !out.contains("inspect hashin"),
            "and must not send the reader chasing a cache never consulted: {out}",
        );
    }

    /// Without the flag the ordinary zero-hit warning still fires — the arm
    /// above must not swallow a genuine total miss.
    #[test]
    fn a_zero_hit_ordinary_run_still_warns() {
        let mut t = build(1, 0, 0);
        t.apply(&ev(0, outcome("//a:x", CacheOutcomeKind::Miss)));
        let out = render_final(&t, &ctx("Build", 60_000), 100_000);
        assert!(out.contains("inspect hashin"), "{out}");
    }

    /// The CI run this fixed: 26,921 remote hits and 3 misses, each remote hit
    /// a local tier miss first. It rendered `50.0% hit rate · 26,924 misses`.
    #[test]
    fn remote_hits_render_as_hits_not_misses() {
        let mut t = build(26_924, 3, 0);
        for i in 0..26_921 {
            let addr = format!("//pkg{}:t{i}", i % 40);
            t.apply(&ev(
                1,
                BuildEventKind::LocalCacheMiss { addr: addr.clone() },
            ));
            t.apply(&ev(
                2,
                BuildEventKind::RemoteCacheHit {
                    addr: addr.clone(),
                    cache: None,
                },
            ));
            t.apply(&ev(2, outcome(addr, CacheOutcomeKind::RemoteHit)));
        }
        for i in 0..3 {
            let addr = format!("//cold:t{i}");
            t.apply(&ev(
                1,
                BuildEventKind::LocalCacheMiss { addr: addr.clone() },
            ));
            t.apply(&ev(
                2,
                BuildEventKind::RemoteCacheMiss { addr: addr.clone() },
            ));
            t.apply(&ev(2, outcome(addr, CacheOutcomeKind::Miss)));
        }
        t.set_closed();
        let out = render_final(&t, &ctx("Build", 60_000), SUMMARY_BUDGET);
        assert!(
            out.contains(
                "| cache | **26,921 hits (0 local, 26,921 remote) · 99.9% hit rate** · 3 misses |"
            ),
            "{out}"
        );
        assert!(
            out.contains("Cache misses by package (3 across 1 packages)"),
            "only the cold package is a miss: {out}"
        );
    }

    #[test]
    fn rebuilt_misses_are_called_out() {
        let mut t = build(4, 1, 0);
        t.apply(&ev(0, outcome("//a:hit", CacheOutcomeKind::LocalHit)));
        t.apply(&ev(0, outcome("//a:cold", CacheOutcomeKind::Miss)));
        for (addr, was) in [
            ("//a:l", CacheHitKind::Local),
            ("//a:r", CacheHitKind::Remote),
        ] {
            let o = match was {
                CacheHitKind::Remote => CacheOutcomeKind::RemoteHit,
                _ => CacheOutcomeKind::LocalHit,
            };
            t.apply(&ev(0, outcome(addr, o)));
            t.apply(&ev(
                1,
                BuildEventKind::CacheHitRebuilt {
                    addr: addr.into(),
                    was,
                },
            ));
        }
        t.set_closed();
        let out = render_final(&t, &ctx("Build", 60_000), SUMMARY_BUDGET);
        assert!(
            out.contains("· 3 misses, 2 of them rebuilt after a hit |"),
            "misses stay inclusive and the rebuilt part is named: {out}"
        );
        assert!(out.contains("1 hits (1 local, 0 remote)"), "{out}");
    }

    /// 26,921 hits and 3 misses is not `100.0%`; one hit in 10,000 is not
    /// `0.0%`. Exact ends stay exact.
    #[test]
    fn rate_never_rounds_to_an_end_it_is_not() {
        let rate = |hits: u64, misses: u64| {
            fmt_rate(CacheCounts::from_parts(hits, 0, misses, 0).hit_rate())
        };
        assert_eq!(rate(26_921, 3), "99.9%");
        assert_eq!(rate(1, 9_999), "0.1%");
        assert_eq!(rate(5, 0), "100.0%");
        assert_eq!(rate(0, 5), "0.0%");
        assert_eq!(rate(1, 1), "50.0%");
        assert_eq!(fmt_rate(None), "n/a");
    }

    /// The all-cached line and the table's cache row start with the same
    /// text for the same counts, so one pattern reads either report.
    #[test]
    fn all_cached_line_and_table_row_share_the_hit_summary() {
        let hits = |n: usize, misses: usize| {
            let mut t = build(n + misses, 0, 0);
            for i in 0..n {
                let o = if i % 2 == 0 {
                    CacheOutcomeKind::LocalHit
                } else {
                    CacheOutcomeKind::RemoteHit
                };
                t.apply(&ev(1, outcome(format!("//h:t{i}"), o)));
            }
            for i in 0..misses {
                t.apply(&ev(1, outcome(format!("//m:t{i}"), CacheOutcomeKind::Miss)));
                t.apply(&ev(
                    2,
                    BuildEventKind::ExecuteEnd {
                        addr: format!("//m:t{i}"),
                        error: None,
                    },
                ));
            }
            t.set_closed();
            t
        };
        let all_cached = hits(4, 0);
        let expected = fmt_hits(&all_cached.counters());
        assert_eq!(expected, "4 hits (2 local, 2 remote) · 100.0% hit rate");
        let md = render_final(&all_cached, &ctx("Build", 60_000), SUMMARY_BUDGET);
        assert!(md.contains("nothing executed"), "{md}");
        assert!(md.contains(&expected), "{md}");

        let with_misses = hits(4, 1);
        let expected = fmt_hits(&with_misses.counters());
        assert_eq!(expected, "4 hits (2 local, 2 remote) · 80.0% hit rate");
        let md = render_final(&with_misses, &ctx("Build", 60_000), SUMMARY_BUDGET);
        assert!(
            md.contains(&format!("| cache | **{expected}** · 1 misses |")),
            "{md}"
        );
    }

    /// Every combination the comment and the job summary can show, through
    /// the real renderers, each after a `=====SCENARIO: <title>` line.
    ///
    /// `cargo test -p plugin-gh gallery -- --ignored --nocapture`
    #[test]
    #[ignore = "prints output for human review; asserts nothing"]
    fn gallery() {
        const HEADING: &str = "heph run -e `label(lint-check) || label(test)`";

        fn result_end(t: &mut Tally, at: u64, addr: &str, error: Option<&str>, log: Option<&str>) {
            t.apply(&ev(
                at,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(addr),
                    error: error.map(Into::into),
                    upstream_of: None,
                    exit_status: error.map(|_| "exit status: 1".into()),
                    exit_code: None,
                    log_tail: log.map(|text| hcore::events::LogTailData {
                        text: text.into(),
                        start_line: 1,
                        streamed: false,
                    }),
                },
            ));
        }
        fn exec_start(t: &mut Tally, at: u64, addr: &str, driver: &str) {
            t.apply(&ev(
                at,
                BuildEventKind::ExecuteStart {
                    output_groups: Vec::new(),
                    log_not_streamed: false,
                    addr: addr.into(),
                    driver: driver.into(),
                    cache: true,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                },
            ));
        }
        /// A matched target that missed the cache and built in `ms`.
        fn built(t: &mut Tally, i: usize, at: u64, ms: u64, driver: &str) {
            let addr = format!("//pkg{}:t{i}", i % 50);
            t.apply(&ev(at, outcome(addr.as_str(), CacheOutcomeKind::Miss)));
            exec_start(t, at, &addr, driver);
            t.apply(&ev(
                at.saturating_add(ms),
                BuildEventKind::ExecuteEnd {
                    addr: addr.clone(),
                    error: None,
                },
            ));
            result_end(t, at.saturating_add(ms), &addr, None, None);
        }
        /// A matched target served from cache.
        fn cached(t: &mut Tally, i: usize, kind: CacheOutcomeKind) {
            let addr = format!("//pkg{}:t{i}", i % 50);
            t.apply(&ev(1_000, outcome(addr.as_str(), kind)));
            result_end(t, 1_000, &addr, None, None);
        }
        fn uploads(t: &mut Tally, queued: usize, done: usize) {
            for i in 0..queued {
                t.apply(&ev(
                    5_000,
                    BuildEventKind::RemoteCacheWriteStart {
                        addr: format!("//up:t{i}"),
                    },
                ));
            }
            for i in 0..done {
                t.apply(&ev(
                    6_000,
                    BuildEventKind::RemoteCacheWriteEnd {
                        addr: format!("//up:t{i}"),
                        error: None,
                    },
                ));
            }
        }
        fn cpu_wait(t: &mut Tally, at: u64, addr: &str) {
            t.apply(&ev(
                at,
                BuildEventKind::AdmissionWaitStart {
                    addr: addr.into(),
                    pool: "cpu".into(),
                    need: 1_000_000,
                    free: 0,
                    ahead: 6,
                    removals_pending: None,
                    yielding_to: None,
                },
            ));
        }
        fn scratch_wait(t: &mut Tally, scratch: &str, addr: &str, ms: u64) {
            t.apply(&ev(
                0,
                BuildEventKind::ScratchLockWaitStart {
                    addr: addr.into(),
                    scratch: scratch.into(),
                    access: "exclusive".into(),
                    holder_pid: None,
                },
            ));
            t.apply(&ev(
                ms,
                BuildEventKind::ScratchLockWaitEnd {
                    addr: addr.into(),
                    scratch: scratch.into(),
                },
            ));
        }
        fn scratch_prepared(t: &mut Tally, scratch: &str, outcome: &str, path_mismatch: bool) {
            t.apply(&ev(
                0,
                BuildEventKind::ScratchPrepareEnd {
                    addr: "//web:bundle".into(),
                    scratch: scratch.into(),
                    outcome: outcome.into(),
                    bytes: 10,
                    path_mismatch,
                    error: None,
                },
            ));
        }
        fn config(t: &mut Tally, fail_fast: bool, scratch_disabled: bool) {
            t.apply(&ev(
                0,
                BuildEventKind::RequestConfig {
                    max_workers: 16,
                    fail_fast,
                    scratch_disabled,
                    resources: Default::default(),
                    units: Default::default(),
                },
            ));
        }
        const GO_FAIL: &str = "--- FAIL: TestCreateUser (0.03s)\n    user_test.go:88: want status 201, got 500\n    user_test.go:91: body: {\"error\":\"nil pointer\"}\nFAIL\nFAIL\tgithub.com/acme/api/users\t0.412s";
        const LINT_FAIL: &str = "src/app.tsx\n  12:3  error  'foo' is defined but never used  @typescript-eslint/no-unused-vars\n\n✖ 1 problem (1 error, 0 warnings)";

        let mut out: Vec<(&str, String)> = Vec::new();

        // A build in progress, nothing wrong.
        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_038 {
            if i % 3 == 0 {
                built(&mut t, i, 2_000, 900, "exec");
            } else {
                cached(&mut t, i, CacheOutcomeKind::RemoteHit);
            }
        }
        out.push((
            "Live comment · running, nothing else going on",
            render_live(&t, &ctx(HEADING, 600_000), COMMENT_LIMIT),
        ));

        uploads(&mut t, 6_998, 1_203);
        for (i, a) in [
            "//go/thirdparty/k8s.io/apimachinery@v0.36.1/pkg/runtime:_golist",
            "//go/thirdparty/github.com/spf13/pflag@v1.0.10:_golist",
            "//go/thirdparty/github.com/google/uuid@v1.6.0:_golist",
        ]
        .into_iter()
        .enumerate()
        {
            cpu_wait(&mut t, 560_000 + i as u64 * 4_000, a);
        }
        exec_start(&mut t, 470_000, "//web:node_modules", "exec");
        exec_start(&mut t, 540_000, "//services/api:image", "oci.image");
        out.push((
            "Live comment · running, uploads backing up, targets waiting for cpu, slow targets",
            render_live(&t, &ctx(HEADING, 600_000), COMMENT_LIMIT),
        ));

        scratch_wait(&mut t, "//web:npm_cache", "//web:node_modules", 894_000);
        scratch_wait(&mut t, "//go:gocache", "//go/cmd/api:bin", 41_000);
        scratch_wait(&mut t, "//go:gocache", "//go/cmd/worker:bin", 12_000);
        out.push((
            "Live comment · same, plus scratch contention",
            render_live(&t, &ctx(HEADING, 900_000), COMMENT_LIMIT),
        ));

        // Scratch caches in trouble.
        let mut t = build(400, 0, 0);
        config(&mut t, false, false);
        for i in 0..120 {
            cached(&mut t, i, CacheOutcomeKind::LocalHit);
        }
        scratch_prepared(&mut t, "//go:gocache", "pulled", true);
        scratch_prepared(&mut t, "//web:npm_cache", "dropped_over_max", false);
        scratch_wait(&mut t, "//web:npm_cache", "//web:node_modules", 61_000);
        out.push((
            "Live comment · a scratch cache restored at the wrong path, another dropped over its max_size",
            render_live(&t, &ctx(HEADING, 200_000), COMMENT_LIMIT),
        ));

        let mut t = build(400, 0, 0);
        config(&mut t, false, true);
        for i in 0..120 {
            built(&mut t, i, 2_000, 900, "exec");
        }
        out.push((
            "Live comment · run with --no-scratch",
            render_live(&t, &ctx(HEADING, 200_000), COMMENT_LIMIT),
        ));

        // Another heph process holds a result lock.
        let mut t = build(400, 0, 0);
        config(&mut t, false, false);
        for i in 0..200 {
            cached(&mut t, i, CacheOutcomeKind::LocalHit);
        }
        t.apply(&ev(
            40_000,
            BuildEventKind::ResultLockWaitStart {
                addr: "//go/cmd/api:bin".into(),
                holder_pid: Some(4412),
                in_use_by_readers: false,
            },
        ));
        out.push((
            "Live comment · stuck on a lock another heph process holds",
            render_live(&t, &ctx(HEADING, 600_000), COMMENT_LIMIT),
        ));

        // Failures while the build keeps going.
        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..700 {
            cached(&mut t, i, CacheOutcomeKind::RemoteHit);
        }
        result_end(
            &mut t,
            90_000,
            "//services/api:test",
            Some("target failed"),
            Some(GO_FAIL),
        );
        exec_start(&mut t, 100_000, "//web:bundle", "exec");
        uploads(&mut t, 300, 120);
        out.push((
            "Live comment · one failure, the build continues",
            render_live(&t, &ctx(HEADING, 182_000), COMMENT_LIMIT),
        ));

        let mut t = build(20_000, 0, 0);
        config(&mut t, false, false);
        for i in 0..8_000 {
            cached(&mut t, i, CacheOutcomeKind::RemoteHit);
        }
        result_end(
            &mut t,
            30_000,
            "//base:proto",
            Some("target failed"),
            Some("proto/api.proto:41:3: \"UserId\" is not defined."),
        );
        result_end(
            &mut t,
            40_000,
            "//web:lint",
            Some("target failed"),
            Some(LINT_FAIL),
        );
        for i in 0..4_117 {
            let pkg = ["//services/api", "//web", "//go/pkg"][i % 3];
            t.apply(&ev(
                50_000,
                BuildEventKind::ResultEnd {
                    failure: None,
                    duplicate: false,
                    upstream_file: None,
                    path: Vec::new(),
                    left_behind: None,
                    cancelled: false,
                    timed_out: None,
                    addr: hcore::events::test_support::addr(&format!("{pkg}:t{i}")),
                    error: Some("dependency failed".into()),
                    upstream_of: Some("//base:proto".into()),
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                },
            ));
        }
        out.push((
            "Live comment · two failures, thousands of targets blocked behind them",
            render_live(&t, &ctx(HEADING, 422_000), COMMENT_LIMIT),
        ));

        let mut t = build(1_291, 0, 0);
        config(&mut t, true, false);
        for i in 0..300 {
            cached(&mut t, i, CacheOutcomeKind::LocalHit);
        }
        result_end(
            &mut t,
            20_000,
            "//services/api:test",
            Some("target failed"),
            Some(GO_FAIL),
        );
        out.push((
            "Live comment · stopped at the first failure (--fail-fast)",
            render_live(&t, &ctx(HEADING, 25_000), COMMENT_LIMIT),
        ));

        // The comment's last write, once the build is over.
        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_291 {
            if i % 4 == 0 {
                built(&mut t, i, 2_000, 1_200, "exec");
            } else {
                cached(&mut t, i, CacheOutcomeKind::RemoteHit);
            }
        }
        scratch_wait(&mut t, "//go:gocache", "//go/cmd/api:bin", 41_000);
        t.set_closed();
        out.push((
            "Live comment, last write · passed",
            render_live(&t, &ctx(HEADING, 1_412_000), COMMENT_LIMIT),
        ));

        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_200 {
            cached(&mut t, i, CacheOutcomeKind::RemoteHit);
        }
        result_end(
            &mut t,
            90_000,
            "//services/api:test",
            Some("target failed"),
            Some(GO_FAIL),
        );
        t.set_closed();
        out.push((
            "Live comment, last write · failed",
            render_live(&t, &ctx(HEADING, 1_412_000), COMMENT_LIMIT),
        ));

        // The job summary, written once at the end.
        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_291 {
            cached(
                &mut t,
                i,
                if i % 5 == 0 {
                    CacheOutcomeKind::LocalHit
                } else {
                    CacheOutcomeKind::RemoteHit
                },
            );
        }
        t.set_closed();
        out.push((
            "Job summary · everything cached",
            render_final(&t, &ctx(HEADING, 41_000), SUMMARY_BUDGET),
        ));

        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_291 {
            if i % 4 == 0 {
                let ms = 1_000 + (i as u64 * 7_919) % 240_000;
                let driver = if i % 8 == 0 { "go.test" } else { "exec" };
                built(&mut t, i, 2_000, ms, driver);
            } else {
                cached(&mut t, i, CacheOutcomeKind::RemoteHit);
            }
        }
        scratch_wait(&mut t, "//go:gocache", "//go/cmd/api:bin", 41_000);
        t.set_closed();
        out.push((
            "Job summary · passed, some targets built",
            render_final(&t, &ctx(HEADING, 724_000), SUMMARY_BUDGET),
        ));

        let mut t = build(400, 0, 0);
        config(&mut t, false, false);
        for i in 0..400 {
            built(&mut t, i, 2_000, 1_500, "exec");
        }
        t.set_closed();
        out.push((
            "Job summary · no cache hits at all",
            render_final(&t, &ctx(HEADING, 2_841_000), SUMMARY_BUDGET),
        ));

        let mut t = build(1_291, 0, 0);
        config(&mut t, false, false);
        for i in 0..1_100 {
            cached(&mut t, i, CacheOutcomeKind::RemoteHit);
        }
        result_end(
            &mut t,
            30_000,
            "//base:proto",
            Some("target failed"),
            Some("proto/api.proto:41:3: \"UserId\" is not defined."),
        );
        result_end(
            &mut t,
            90_000,
            "//services/api:test",
            Some("target failed"),
            Some(GO_FAIL),
        );
        t.set_closed();
        out.push((
            "Job summary · failed",
            render_final(&t, &ctx(HEADING, 468_000), SUMMARY_BUDGET),
        ));

        for (title, md) in out {
            println!("=====SCENARIO: {title}\n{md}");
        }
    }
}
