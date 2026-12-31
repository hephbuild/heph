# Writing

One style of English for code comments, docs, and everything Claude writes for a person.

## The English

These are the writing rules of ASD-STE100 (Simplified Technical English), without its dictionary.

- A sentence has at most 25 words and holds one idea.
- Use the active voice and the present tense.
- Use one name for each thing, everywhere. Do not switch words for variety.
- Put at most three nouns in a row: "the lock of the target cache entry", not "target cache entry lock guard".
- Use short, common words. Normal software words (mutex, hash, sandbox) are fine.
- No idioms, no metaphors, no invented words. No asides between dashes.
- Write whole sentences. Make a text shorter by leaving things out, not by dropping words.

## Comments

1. **Comment only what the code cannot say**: a reason, a limit, a trap, a surprising result. If a better name makes the comment unnecessary, delete the comment.
2. **Stand alone.** No spec IDs (`I1`, `D30`), spec sections, stage numbers, bare PR numbers, dates, or "confirmed by the user". Write the rule itself instead. A link to `docs/*.md` is allowed only as further reading, when the comment is complete without it.
3. **Describe the code as it is now.** History belongs in the commit and the PR.
4. **Two exceptions to rule 3.** Compatibility: what older data or plugins need. Bad behaviour: why a limitation exists, or what breaks without this code.
5. **A regression test states the failure it prevents**, in the present: "Without this, a failing target loses its log".
6. **Links are evidence, not context.** An RFC, an upstream bug or a heph PR that shows the problem may be linked by full URL, after the comment has stated the fact. If a comment already cites a PR that shows the problem, keep it as the full link.
7. **Lead with the point, and keep it short.** One to three sentences is normal. A module header may be longer if it explains a design that spans files.
8. `// SAFETY:` comments and public API docs stay, and follow the same rules.

These rules also hold for test names and assertion messages.

`///` on a CLI flag or a config field is the text of `--help` or of the config schema. Users read it.

`tools/comment-check` runs in `lint` and rejects what a program can find: spec IDs, bare PR numbers, dates and references to a design doc. A value that only looks like one goes in backticks. `code-quality` reviews the rest.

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

## Docs

`docs/`, the READMEs and `CONTRIBUTING.md` use the same English and stand alone too. The differences:

- A doc explains fully. The length limit in rule 7 is for comments.
- An invariant has its text, not a number, unless the same doc defines the number.
- "Upgrading" and "Migrating" sections are compatibility notes and stay.
- A record of measurements keeps its dates.
- Error messages, comments and links point to headings. Before you change a heading, search for it.

## Writing to people

Chat replies, questions, PR descriptions, commit messages, review comments, specs and published pages:

- **Start with the answer or the result.** Then give the reason, then what you need from the reader.
- **Stand alone.** Say what a thing is before you use its ID, code name or abbreviation.
- **Do not invent labels.** Use the name the reader already knows.
- **Say what is not done or not checked**, in the same plain words.

History, dates and short PR numbers are fine here. The limits on them are for comments.

- No: "Board r2 folded, I5 delete-under-lock fixed, CI green, ready to merge bottom-up."
- Yes: "Both PRs are ready to merge, starting with the lower one. CI passes. The second review found one bug: files were deleted without holding the lock. That is fixed."

Internal text is exempt: reasoning, and the reports that agents send each other. Rewrite it to these rules before any of it goes into code, a comment, a commit, a PR or a chat reply. A brief for another agent is not exempt, because a clipped brief gives worse results.
