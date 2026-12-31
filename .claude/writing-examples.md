# Writing examples

Examples for the rules in `.claude/writing.md`. Read them when a rule is unclear or when you review comments. `CLAUDE.md` does not import this file, because every session would pay for it.

## Comments

```rust
// No: cites a spec, an approval and a date.
/// How many failures the report draws as full boxes; each further one gets
/// one line (D7b, U7: confirmed by the user, 2026-11-27).

// Yes
/// The report draws at most this many failures as full boxes. Each further
/// failure gets one line.
```

```rust
// No: tells the history of the test.
/// This used to assert the opposite, gated on `is_top`. The gate was never
/// justified in its commit, and it made tree state depend on how the run was
/// phrased: `heph run //pkg:fmt` formatted, `heph run //pkg:consumer` did not.

// Yes: gives the reason.
/// An `in_place` target writes to the tree even when it is only a dependency.
/// Otherwise the tree would depend on the command: `heph run //pkg:fmt` would
/// format the file, but `heph run //pkg:consumer` would not.
```

A regression test states the failure it prevents, in the present: "Without this, a failing target loses its log".

## Nouns

- No: "target cache entry lock guard"
- Yes: "the lock of the target cache entry"

## Messages to people

- No: "Board r2 folded, I5 delete-under-lock fixed, CI green, ready to merge bottom-up."
- Yes: "Both PRs are ready to merge, starting with the lower one. CI passes. The second review found one bug: files were deleted without holding the lock. That is fixed."
