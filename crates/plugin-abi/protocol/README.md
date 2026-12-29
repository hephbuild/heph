# What heph has promised to plugins

These files are the written record of what heph has promised to the plugins that people have built. They
are plain text because CI compares them with `master` (`scripts/protocol-frozen.sh`), and because a tool
in any language can read them: `tools/pluginmanifest`, in Go, reads the ledger.

| File | What it records | What changes it |
|---|---|---|
| `ledger.txt` | each number of the protocol, with a digest of what it adds and a title | append a line with any digest, then `cargo run -p protogen -- seal` writes the right one |
| `heph.txt` | the lowest number that heph speaks, the features it offers, and what it needs of every plugin | by hand; `cargo test -p plugin-abi --lib agree::` prints the lines to append |
| `limits.txt` | every limit, and which way it may still move | by hand, with the table in `src/limits.rs`; `cargo test -p plugin-abi --lib limits::` compares the two |
| `marks.txt` | what each message and field is for, above all whether it is in a cache key | by hand; `cargo run -p protogen -- check` names each line that is missing, wrong or left over |
| `exceptions.txt` | the breaks that the owner has decided. Nobody else adds a line | by hand |
| `agree.vectors` | pairs of first messages (hellos), and what the two sides make of them. It only grows | `cargo test -p plugin-abi --lib write_agree_vectors -- --ignored` |

How to change the protocol: `docs/PLUGIN_PROTOCOL.md`.
