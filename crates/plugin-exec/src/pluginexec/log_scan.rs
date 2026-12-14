//! `retry_on_log`: the target's patterns, and the line scanner that matches
//! them against the raw output of a run (engine-retry spec D7).
//!
//! The scanner sees what the process wrote, before redaction (E2), and turns
//! it into a typed fact at once: the index of the first pattern that matched.
//! Its verdict is a function of each stream's bytes alone, never of how they
//! were cut into chunks.

use std::sync::Arc;

/// The most of one line that is matched. A longer line is matched on its
/// first `LINE_CAP` bytes, and the rest is skipped up to the next newline.
pub(crate) const LINE_CAP: usize = 64 * 1024;

/// A target's `retry_on_log`, compiled once at parse.
#[derive(Debug)]
pub(crate) struct LogPatterns {
    /// The patterns as written, for the retry's detail and `inspect def`.
    sources: Vec<String>,
    set: regex::bytes::RegexSet,
}

impl LogPatterns {
    /// Compile `patterns` into one set. An invalid pattern, or one holding a
    /// literal newline (a pattern never spans lines), is refused naming it.
    /// `None` for an empty list: the option is off.
    pub(crate) fn compile(patterns: Vec<String>) -> anyhow::Result<Option<Arc<Self>>> {
        if patterns.is_empty() {
            return Ok(None);
        }
        for (i, p) in patterns.iter().enumerate() {
            // `utf8(false)`, as `regex::bytes` parses: `(?-u)\xff` is a byte.
            let hir = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(p)
                .map_err(|e| {
                    anyhow::anyhow!("`retry_on_log[{i}]` is not a valid regular expression: {e}")
                })?;
            if matches_a_literal_newline(&hir) {
                anyhow::bail!(
                    "`retry_on_log[{i}]` ({p:?}) contains a newline: output is matched one line \
                     at a time, so a pattern never spans lines"
                );
            }
        }
        let set = regex::bytes::RegexSet::new(&patterns)
            .map_err(|e| anyhow::anyhow!("`retry_on_log` does not compile: {e}"))?;
        Ok(Some(Arc::new(Self {
            sources: patterns,
            set,
        })))
    }

    /// The pattern at `index`, as written.
    pub(crate) fn source(&self, index: usize) -> &str {
        self.sources.get(index).map_or("", String::as_str)
    }

    /// The lowest index of a pattern matching `line`. Every line takes one
    /// `is_match` pass of the whole set, whatever the pattern count; the
    /// overlapping `matches` pass that names the index runs on a matching
    /// line only, which ends the scan, so at most once per run.
    fn first_match(&self, line: &[u8]) -> Option<usize> {
        if !self.set.is_match(line) {
            return None;
        }
        self.set.matches(line).into_iter().next()
    }
}

impl serde::Serialize for LogPatterns {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.sources.serialize(s)
    }
}

/// Whether `hir` holds a literal `\n` anywhere (`\n`, `\x0a`, a newline
/// typed into the pattern). A class that merely admits one (`[^a]`) is
/// allowed: it can never see a newline, since lines are split on it.
fn matches_a_literal_newline(hir: &regex_syntax::hir::Hir) -> bool {
    use regex_syntax::hir::HirKind;
    match hir.kind() {
        HirKind::Literal(lit) => lit.0.contains(&b'\n'),
        HirKind::Repetition(r) => matches_a_literal_newline(&r.sub),
        HirKind::Capture(c) => matches_a_literal_newline(&c.sub),
        HirKind::Concat(hs) | HirKind::Alternation(hs) => hs.iter().any(matches_a_literal_newline),
        HirKind::Empty | HirKind::Class(_) | HirKind::Look(_) => false,
    }
}

/// One stream's unfinished line.
#[derive(Default)]
struct LineBuf {
    /// The line so far: at most [`LINE_CAP`] + 1 bytes, the one past the cap
    /// telling a CRLF ending from a longer line.
    buf: Vec<u8>,
    /// The current line was already matched on its first [`LINE_CAP`] bytes;
    /// the rest is skipped up to the next newline.
    skipping: bool,
}

/// The bytes of a complete `line` (newline excluded) that are matched: one
/// trailing `\r` dropped, so `$` works on CRLF output, then the first
/// [`LINE_CAP`] bytes.
fn matched_part(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.get(..LINE_CAP).unwrap_or(line)
}

/// The line scanner for one run: a buffer per stream, and the verdict.
pub(crate) struct LogScan {
    patterns: Arc<LogPatterns>,
    out: LineBuf,
    err: LineBuf,
    /// The index of the first pattern that matched; the scanner is off once set.
    verdict: Option<usize>,
    finished: bool,
}

/// Which stream a chunk came from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Stream {
    Out,
    Err,
}

impl LogScan {
    pub(crate) fn new(patterns: Arc<LogPatterns>) -> Self {
        Self {
            patterns,
            out: LineBuf::default(),
            err: LineBuf::default(),
            verdict: None,
            finished: false,
        }
    }

    pub(crate) fn patterns(&self) -> &LogPatterns {
        &self.patterns
    }

    /// Scan a chunk of `stream`. Complete lines are matched as slices of the
    /// chunk; only the unfinished tail is copied.
    pub(crate) fn push(&mut self, stream: Stream, chunk: &[u8]) {
        if self.verdict.is_some() || self.finished {
            return;
        }
        let lb = match stream {
            Stream::Out => &mut self.out,
            Stream::Err => &mut self.err,
        };
        let mut rest = chunk;
        while let Some(nl) = memchr::memchr(b'\n', rest) {
            let (line, tail) = rest.split_at(nl);
            rest = tail.get(1..).unwrap_or_default();
            if lb.skipping {
                lb.skipping = false;
                continue;
            }
            let hit = if lb.buf.is_empty() {
                self.patterns.first_match(matched_part(line))
            } else {
                let room = (LINE_CAP + 1).saturating_sub(lb.buf.len());
                lb.buf
                    .extend_from_slice(line.get(..room.min(line.len())).unwrap_or(line));
                let hit = self.patterns.first_match(matched_part(&lb.buf));
                lb.buf.clear();
                hit
            };
            if hit.is_some() {
                self.verdict = hit;
                return;
            }
        }
        if lb.skipping || rest.is_empty() {
            return;
        }
        let room = (LINE_CAP + 1).saturating_sub(lb.buf.len());
        if rest.len() <= room {
            lb.buf.extend_from_slice(rest);
            return;
        }
        // Past the cap with no newline: the line is longer than LINE_CAP + 1,
        // so its first LINE_CAP bytes are what is matched, whatever follows.
        lb.buf.extend_from_slice(rest.get(..room).unwrap_or(rest));
        let hit = self
            .patterns
            .first_match(lb.buf.get(..LINE_CAP).unwrap_or(&lb.buf));
        lb.buf.clear();
        lb.skipping = true;
        self.verdict = hit;
    }

    /// End of output: match each stream's unfinished last line, as the log has
    /// it. Idempotent, and also what the caller runs when the post-wait drain
    /// timed out and the tee was dropped mid-stream.
    pub(crate) fn finish(&mut self) -> Option<usize> {
        if !self.finished {
            self.finished = true;
            for lb in [&mut self.out, &mut self.err] {
                if self.verdict.is_none() && !lb.skipping && !lb.buf.is_empty() {
                    self.verdict = self.patterns.first_match(matched_part(&lb.buf));
                }
                lb.buf = Vec::new();
            }
        }
        self.verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(p: &[&str]) -> Arc<LogPatterns> {
        LogPatterns::compile(p.iter().map(|s| (*s).to_string()).collect())
            .expect("compile")
            .expect("non-empty")
    }

    /// The verdict over `stdout` cut at `cuts`.
    fn scan_cut(p: &Arc<LogPatterns>, bytes: &[u8], cuts: &[usize]) -> Option<usize> {
        let mut s = LogScan::new(Arc::clone(p));
        let (mut rest, mut at) = (bytes, 0);
        for &c in cuts {
            let (head, tail) = rest.split_at(c - at);
            s.push(Stream::Out, head);
            (rest, at) = (tail, c);
        }
        s.push(Stream::Out, rest);
        s.finish()
    }

    fn scan(p: &Arc<LogPatterns>, bytes: &[u8]) -> Option<usize> {
        scan_cut(p, bytes, &[])
    }

    /// Every split into two and three chunks gives the whole-buffer verdict.
    fn assert_chunking_invariant(p: &Arc<LogPatterns>, bytes: &[u8]) -> Option<usize> {
        let whole = scan(p, bytes);
        for i in 0..=bytes.len() {
            assert_eq!(scan_cut(p, bytes, &[i]), whole, "split at {i} of {bytes:?}");
            for j in i..=bytes.len() {
                assert_eq!(scan_cut(p, bytes, &[i, j]), whole, "splits {i},{j}");
            }
        }
        let byte_at_a_time: Vec<usize> = (1..bytes.len()).collect();
        assert_eq!(scan_cut(p, bytes, &byte_at_a_time), whole, "byte at a time");
        whole
    }

    #[test]
    fn log_scan_every_chunking_gives_the_same_verdict() {
        let p = pats(&["connection reset$", "^E[0-9]+:", "TOO(MANY)?REQUESTS"]);
        let inputs: &[&[u8]] = &[
            b"",
            b"\n\n",
            b"ok\nconnection reset\r\nmore\n",
            b"ok\nconnection reset by peer\n",
            b"x E1: no\nE42: yes",
            b"TOOMANYREQUESTS",
            b"partial TOOMANY",
            b"\xff\xfe E1:\n\xc3\xa9E7: \n",
            b"a\r\rconnection reset\r",
        ];
        for bytes in inputs {
            assert_chunking_invariant(&p, bytes);
        }
        assert_eq!(scan(&p, b"ok\nconnection reset\r\nmore\n"), Some(0));
        assert_eq!(scan(&p, b"x E1: no\nE42: yes"), Some(1));
    }

    #[test]
    fn log_scan_a_line_split_across_chunks() {
        let p = pats(&["reset by peer"]);
        assert_eq!(
            scan_cut(&p, b"read: connection reset by peer\n", &[12, 20]),
            Some(0)
        );
    }

    #[test]
    fn log_scan_interleaved_stdout_stderr_partials() {
        let p = pats(&["^boom$"]);
        let mut s = LogScan::new(Arc::clone(&p));
        // Halves of one line on each stream: never spliced into one.
        s.push(Stream::Out, b"bo");
        s.push(Stream::Err, b"om\n");
        s.push(Stream::Out, b"x\n");
        assert_eq!(s.finish(), None);

        let mut s = LogScan::new(p);
        s.push(Stream::Out, b"bo");
        s.push(Stream::Err, b"noise\nbo");
        s.push(Stream::Out, b"om\n");
        assert_eq!(s.finish(), Some(0));
    }

    #[test]
    fn log_scan_a_final_line_with_no_newline() {
        let p = pats(&["fatal$"]);
        assert_eq!(scan(&p, b"one\nfatal"), Some(0));
        // A drain that timed out: the tee is dropped, `finish` runs on the
        // bytes received, and runs once.
        let mut s = LogScan::new(p);
        s.push(Stream::Err, b"one\nfat");
        s.push(Stream::Err, b"al");
        assert_eq!(s.finish(), Some(0));
        assert_eq!(s.finish(), Some(0));
    }

    #[test]
    fn log_scan_crlf_with_dollar() {
        let p = pats(&["refused$"]);
        assert_eq!(
            assert_chunking_invariant(&p, b"connect: refused\r\n"),
            Some(0)
        );
        // Only one `\r` is a line ending's.
        assert_eq!(scan(&p, b"connect: refused\r\r\n"), None);
    }

    #[test]
    fn log_scan_cr_only_progress_up_to_the_cap() {
        let p = pats(&["DONE 42"]);
        let mut early = b"\r10%".repeat(100);
        early.extend_from_slice(b"\rDONE 42");
        early.extend_from_slice(&b"\r99%".repeat(100_000));
        assert_eq!(scan(&p, &early), Some(0), "within the first 64 KiB");

        let mut late = b"\r10%".repeat(LINE_CAP / 4 + 1);
        late.extend_from_slice(b"\rDONE 42");
        assert_eq!(scan(&p, &late), None, "past the cap, no newline");
        late.extend_from_slice(b"\nDONE 42\n");
        assert_eq!(scan(&p, &late), Some(0), "the next line is matched again");
    }

    #[test]
    fn log_scan_a_match_at_64k_and_at_64k_plus_one() {
        let p = pats(&["XY"]);
        let mut at_cap = vec![b'.'; LINE_CAP - 2];
        at_cap.extend_from_slice(b"XY.......\n");
        let mut past_cap = vec![b'.'; LINE_CAP - 1];
        past_cap.extend_from_slice(b"XY.......\n");
        for cuts in [&[][..], &[1], &[LINE_CAP - 1], &[LINE_CAP], &[LINE_CAP + 1]] {
            assert_eq!(
                scan_cut(&p, &at_cap, cuts),
                Some(0),
                "ends at 64 KiB: {cuts:?}"
            );
            assert_eq!(
                scan_cut(&p, &past_cap, cuts),
                None,
                "ends at 64 KiB+1: {cuts:?}"
            );
        }
        // Exactly 64 KiB, then CRLF, then exactly 64 KiB + 1 with CRLF.
        let mut exact = vec![b'.'; LINE_CAP - 2];
        exact.extend_from_slice(b"XY\r\n");
        let q = pats(&["XY$"]);
        for cut in [LINE_CAP - 1, LINE_CAP, LINE_CAP + 1, LINE_CAP + 2] {
            assert_eq!(scan_cut(&q, &exact, &[cut]), Some(0), "cut {cut}");
        }
    }

    #[test]
    fn log_scan_a_cut_mid_utf8() {
        let p = pats(&["(?u)é{3}"]);
        let bytes = "x ééé y\n".as_bytes();
        assert_eq!(assert_chunking_invariant(&p, bytes), Some(0));
    }

    #[test]
    fn log_scan_several_patterns_on_one_line() {
        let p = pats(&["b", "a", "c"]);
        assert_eq!(scan(&p, b"c a b\n"), Some(0), "the lowest index wins");
        let p = pats(&["zzz", "a", "c"]);
        assert_eq!(scan(&p, b"c a\n"), Some(1));
    }

    #[test]
    fn log_scan_is_off_after_the_first_match() {
        let p = pats(&["second", "first"]);
        let mut s = LogScan::new(p);
        s.push(Stream::Out, b"first\nsecond\n");
        assert_eq!(s.finish(), Some(1), "the first line to match decides");
        let mut s = LogScan::new(pats(&["x"]));
        s.push(Stream::Out, b"x\npartial");
        assert!(s.out.buf.is_empty(), "nothing buffered once it matched");
    }

    #[test]
    fn log_scan_empty_output() {
        let p = pats(&[".*"]);
        assert_eq!(scan(&p, b""), None);
        let mut s = LogScan::new(p);
        s.push(Stream::Out, b"");
        s.push(Stream::Err, b"");
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn log_scan_non_utf8_bytes() {
        let p = pats(&[r"(?-u)\xff\xfe", "after"]);
        assert_eq!(assert_chunking_invariant(&p, b"a\xff\xfeb\n"), Some(0));
        assert_eq!(scan(&p, b"\xc3\n\xffafter\n"), Some(1));
    }

    #[test]
    fn log_scan_a_10_mib_line_with_no_newline() {
        let p = pats(&["needle"]);
        let mut big = vec![b'a'; 10 << 20];
        let mut s = LogScan::new(Arc::clone(&p));
        for c in big.chunks(64 * 1024 + 7) {
            s.push(Stream::Out, c);
            assert!(s.out.buf.len() <= LINE_CAP + 1, "bounded buffer");
        }
        assert_eq!(s.finish(), None);
        // The needle past the cap is never seen; at the start it is.
        big.splice(0..6, *b"needle");
        assert_eq!(scan(&p, &big), Some(0));
    }

    #[test]
    fn log_scan_patterns_refuse_a_newline_and_bad_syntax() {
        let compile = |p: &str| LogPatterns::compile(vec![p.to_string()]);
        for bad in [r"a\nb", "a\nb", r"\x0a", r"(foo|a\nb)"] {
            let e = compile(bad).expect_err(bad);
            assert!(format!("{e:#}").contains("newline"), "{bad}: {e:#}");
        }
        let e = compile("(unclosed").expect_err("bad syntax");
        assert!(format!("{e:#}").contains("retry_on_log[0]"), "{e:#}");
        // A class that admits a newline is fine, and so is an escaped backslash.
        compile(r#"[^"]*x"#).expect("a class admitting a newline");
        compile(r"\\n").expect("an escaped backslash, then n");
        assert!(LogPatterns::compile(vec![]).expect("empty").is_none());
    }
}
