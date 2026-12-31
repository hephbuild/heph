# The `.hephconfig` schema

`heph tool config-schema` prints the JSON Schema (draft 2020-12) of
`.hephconfig`, its legacy name `.hephconfig2`, and every profile laid over
them (`ci.hephconfig`). An editor uses it, through yaml-language-server, for
completion, hover and validation.

```sh
heph tool config-schema > tools/hephconfig.schema.json
```

The schema comes from the binary, not from a website. In a workspace that pins a
version, the self-upgrade first re-executes into that version. The schema is then
the pinned version's, and it matches the parser that will read the file.
The command reads no config and starts no engine. It therefore also runs outside
a workspace, and next to a config with keys that this binary does not know.

The command is the only supported source of the schema: heph publishes no
copy of it.

## Stability

What a consumer may rely on:

- **Stable.** The command exists, exits 0, and prints exactly one JSON
  document on stdout. Its `$schema` is draft 2020-12. If the draft changes, this
  page says so.
- **Stable in meaning.** The document validates the config of the binary that
  printed it. The parser decides what loads.
- **Not stable.** These may change: key order, the names under `$defs`, which
  definitions are inlined, titles and descriptions, and the structure of
  alternatives (`anyOf`, `oneOf`, `if`/`then`). Give the whole document to a
  validator, and do not `$ref` into it from another schema.
- **Whitespace.** The document is pretty-printed on a terminal and is one line
  when piped, like every JSON heph prints (`docs/JSON_OUTPUT.md`).
- **Flags.** `--json` prints the same document and `--jq` filters it. You need
  neither to get the schema. `--fields` does not apply.

## Getting the schema from a tool

An editor plugin or script that runs the command should:

- Use the output only if the command exits 0 **and** stdout parses as JSON
  with a `$schema` key. Otherwise use no schema, or a copy that the tool
  generated earlier, and do not retry.
- Run it with a timeout. In a workspace that pins a version, the binary may
  download that version before the command runs.

The command fails in these cases, and the fallback covers all of them:

- The workspace pins a heph older than this command. clap rejects the
  unrecognized subcommand, with exit code 2.
- The workspace pins a version, the pinned binary is not installed yet, and the
  machine is offline. The download fails.
- The `.hephconfig` is not valid YAML at all. The self-upgrade fails to read the
  pin before the command runs. The same holds for `heph version`.

## Editors

Write the schema to a file the editor can read, and generate it again when the
pin changes. Use one of these paths:

- A tracked path in the repository, for example `tools/hephconfig.schema.json`.
  The whole team then gets the schema.
- A path for one user, outside the repository.

Do not write it to `.heph/`. That directory is the heph home. It is gitignored,
and it holds the cache, locks and sandboxes.

No URL serves the schema: it comes only from the command. Without a working
binary, an editor gets no schema, or a copy generated earlier.

**Neovim (0.11+, yamlls).** Treat the config files as YAML, then map the
schema to them:

```lua
vim.filetype.add({
  filename = {
    [".hephconfig"] = "yaml",
    [".hephconfig2"] = "yaml",
  },
  pattern = {
    [".*%.hephconfig2?$"] = "yaml",
  },
})

vim.lsp.config("yamlls", {
  settings = {
    yaml = {
      schemas = {
        ["/path/to/repo/tools/hephconfig.schema.json"] = {
          "**/.hephconfig",
          "**/*.hephconfig",
          "**/.hephconfig2",
          "**/*.hephconfig2",
        },
      },
    },
  },
})
vim.lsp.enable("yamlls")
```

The `**/` globs match the base file and every profile, in any directory.

**One file.** A modeline at the top of the file works in any editor that runs
yaml-language-server:

```yaml
# yaml-language-server: $schema=tools/hephconfig.schema.json
```

**VS Code.** The heph extension does not register the schema yet. Until it
does, map the file in the YAML extension's `yaml.schemas` setting, with the
same globs as for Neovim.

## The contract

The schema never rejects a config the parser loads, with one named exemption.
It may be looser than the parser.

**The exemption: numbers in string fields.** serde_yaml reads a plain number
or boolean into a field that holds text: `version: 1`, `homeDir: 5`,
`skip: [2024]` and `scope: true` all load. The schema keeps `type: string` on
those fields anyway. A number where heph expects text is almost always a mistake:
`version: 1.10` loads as `1.1`. If you quote the value (`version: "1.10"`), the
schema and the parser agree.

The tests in `crates/config/src/schema.rs` compare the schema with the parser:

- on every config in `example/`;
- on a table of edge cases;
- at every position the schema describes, on each kind of YAML value: a number,
  a string, a boolean, `~`, an empty value, a sequence and a mapping.

The exemption is the only disagreement that those tests allow, and a table lists
its cases.

The tests read scalars as serde_yaml does. yaml-language-server reads them by the
YAML 1.2 core schema. For ordinary values the two agree. An unusual scalar
(`0b101`, `0o17`, a tag like `!fs`) may have a different type in the editor than
in the tests.

## What the schema does not check

Where the schema is looser than the parser:

- **Value limits a pattern cannot express.** The schema accepts a resource amount
  above `u64::MAX`, and a `cpu` fraction below 0.000001. Otherwise the patterns
  match the parser's grammar for counts, CPUs, sizes and percentages exactly.
- **`~` where an empty value loads.** `resources:` with nothing after it loads
  as no pools. `plugins:`, `caches:` and similar keys also load when empty. JSON
  has one `null` for both an empty value and `~`. The schema therefore accepts
  `resources: ~`, which the parser refuses.
- **Plugin `options`.** Each plugin checks its own keys. The schema only says
  that `options` is a map.
- **Profile merges.** The schema sees one file. A profile that sets a cache's
  `read` without a `uri`, or a custom pool's value without its unit, is valid
  on its own. heph checks that the merged result is complete when it loads the
  files together.
