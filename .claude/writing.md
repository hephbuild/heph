# Writing

One style of English for code comments, docs, and everything Claude writes for a person. Examples: `.claude/writing-examples.md`. Every session loads this file, so keep it short.

## The English

The writing rules of ASD-STE100 (Simplified Technical English), without its dictionary:

- A sentence has at most 25 words and holds one idea.
- Use the active voice and the present tense.
- Use one name for each thing, everywhere.
- Put at most three nouns in a row.
- Use short, common words. Normal software words (mutex, hash) are fine.
- No idioms, metaphors or invented words. No asides between dashes.
- Write whole sentences. Shorten a text by leaving things out, not by dropping words.

## Comments

These rules also hold for test names and assertion messages.

1. **Comment only what the code cannot say**: a reason, a limit, a trap. Prefer a better name to a comment.
2. **Stand alone.** No spec IDs (`I1`, `D30`), spec sections, stage numbers, bare PR numbers, dates or approvals. Write the rule itself. Link `docs/*.md` only as further reading.
3. **Describe the code as it is now**, without history. Two exceptions: what older data or plugins need, and why a limitation exists or what breaks without this code.
4. **A regression test states the failure it prevents**, in the present.
5. **Links are evidence, not context.** State the fact, then link the RFC, upstream bug or heph PR that shows the problem, by full URL. Keep such a link that is already there.
6. **Lead with the point.** One to three sentences is normal. A module header may be longer.
7. `// SAFETY:` comments and public API docs stay, and follow the same rules.

`///` on a CLI flag or a config field is text that users read.

`tools/comment-check` rejects in `lint` what a program can find. A value that only looks like a spec ID goes in backticks. `code-quality` reviews the rest.

## Docs

`docs/`, the READMEs and `CONTRIBUTING.md` use the same English and stand alone too. The differences:

- A doc explains fully, at any length.
- An invariant has its text, not a number, unless the same doc defines the number.
- "Upgrading" and "Migrating" sections stay. A record of measurements keeps its dates.
- Before you change a heading, search for links to it.

## Writing to people

Chat replies, questions, PR descriptions, commit messages, review comments, specs and published pages:

- **Start with the answer or the result.** Then give the reason, then what you need from the reader.
- **Stand alone.** Say what a thing is before you use its ID, code name or abbreviation. Do not invent labels.
- **Say what is not done or not checked.**

History, dates and short PR numbers are fine here.

Reasoning and the reports that agents send each other are exempt. Rewrite them to these rules before any of it goes into code, a commit, a PR or a reply. Briefs for agents are not exempt.
