//! Guards the consumer read chokepoint (D9 of group-scoped dep keys).
//!
//! A consumer's key record for a hashed input holds the dep's entries of the
//! group the input selects (K1, "keyed ⊇ visible"). That holds only while
//! every read a consumer makes of a dep on its own behalf — staging, approval,
//! a `${read://}` value, the runner config, a transparent group's members —
//! selects the same group, which `Engine::result_for(&TargetAddr)` does by
//! construction, and `Engine::result_settled(&TargetAddr)`, which staging uses,
//! through it. A direct read with a hand-picked matcher compiles, passes its
//! own tests, and quietly lets a run see what its key does not hold. Nothing
//! else in the tree would notice.
//!
//! Scanning the consumer-side files for the call is the check: scanning for
//! `OutputMatcher::All` across the engine cannot work (it would miss a
//! hand-built `Exact(..)`, and most hits are tests). Producer-side reads (the
//! key's own read in `meta.rs`, `result.rs`) are outside these files.

use crate::execrunner_gate::repo_root;

/// The files whose every dep read is a consumer's.
const CONSUMER_FILES: &[&str] = &[
    "crates/engine/src/engine/execute.rs",
    "crates/engine/src/engine/deferred.rs",
    "crates/engine/src/engine/execrunner_host.rs",
    "crates/engine/src/engine/approval.rs",
    "crates/engine/src/engine/transparent_merge.rs",
];

/// A read that takes a matcher from its caller, however it is spelled.
const DIRECT_READ: &[&str] = &[
    ".result_addr(",
    "::result_addr(",
    ".result_with_realize(",
    "::result_with_realize(",
];

/// Reads allowed by text. The tool count's subset read: a tool input selecting
/// several groups has each counted output's artifacts read alone, a subset of
/// what staging read for the same reference.
const ALLOWED: &[&str] =
    &["result_addr(rc.clone(), &input.target.addr, OutputMatcher::Exact(vec![output.clone()])"];

/// The code of `line`: everything before a `//` comment, so prose naming the
/// call is not a call.
fn code(line: &str) -> &str {
    line.split_once("//").map_or(line, |(code, _)| code)
}

#[test]
fn consumer_reads_go_through_result_for() {
    let root = repo_root();
    let mut offenders = Vec::new();
    let mut allowed_seen = vec![false; ALLOWED.len()];
    for rel in CONSUMER_FILES {
        let text = std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| {
            panic!("{rel}: {e}; a consumer file moved, so this gate scans nothing there")
        });
        for (n, line) in text.lines().enumerate() {
            let code = code(line);
            if !DIRECT_READ.iter().any(|pat| code.contains(pat)) {
                continue;
            }
            match ALLOWED.iter().position(|ok| code.contains(ok)) {
                Some(i) => allowed_seen[i] = true,
                None => offenders.push(format!("{rel}:{}: {}", n + 1, line.trim())),
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these read a dep on a consumer's behalf with a matcher of their own, so \
         the run can see a group its key does not hold (K1):\n  {}\n\nRead \
         through `Engine::result_for(rs, &TargetAddr, opts)`, which selects what \
         the reference's key record holds.",
        offenders.join("\n  ")
    );
    for (ok, seen) in ALLOWED.iter().zip(allowed_seen) {
        assert!(
            seen,
            "the allowed read `{ok}` is no longer in any consumer file: drop it \
             from ALLOWED so the gate keeps meaning what it says"
        );
    }
}

#[test]
fn comments_are_not_reads() {
    assert!(!code("// engine.result_addr(rs, a, All)").contains(".result_addr("));
    assert!(code("x.result_addr(rs) // why").contains(".result_addr("));
}
