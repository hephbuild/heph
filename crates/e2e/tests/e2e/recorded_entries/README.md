# Cache entries of a released heph

`v1.0.0-alpha-build.675.4635+g0a5ff686` wrote these entries on 2026-12-27. It is the
newest release with the key format `k3` (`heph_darwin_arm64` of
`hephbuild/heph-artifacts-v1`, sha256
`dc8939d9a37bc61d04ecdc98bb5d47fc046961d2142f4e2e554159852a22af6d`).
`recorded_entries.rs` reads them: no heph that writes `k4` keys may use one of them as
its own.

**Never write these files again with a newer heph, and never edit them.** They
represent what is in users' caches. The test checks that a new heph does not use an
old heph's entries as its own. With entries that the new heph wrote, it would prove
nothing.

If a test here fails, the engine changed: a key is different, or the engine no longer
reads an entry. If that is on purpose, change what the test expects, not the files.
`workspace/` belongs to the recording: another `BUILD` has other keys.

## What is here

- `workspace/`: the four targets and their one source file.
- `remote/`: the `file://` remote cache, as the release left it.
- `local/cache.db`: the local store (`.heph/cache/cache.db`), schema version 2:
  one row per manifest and per output, keyed by address, key and name. The
  release left most of it in the write-ahead log; `sqlite3 cache.db 'PRAGMA
  wal_checkpoint(TRUNCATE)'` on a copy moved that into the file and changed no
  row. The rest of `.heph` (locks, `fswalk.db`) is not needed for a hit.

## How it was written

`.hephconfig`, beside `workspace/`'s files in an empty directory:

```yaml
plugins:
  - builtin: buildfile
    options:
      patterns:
        - BUILD
  - builtin: exec
    options:
      coreutils: false
      path: [/usr/bin, /bin]
  - builtin: bash
    options:
      coreutils: false
      path: [/usr/bin, /bin]
caches:
  recorded:
    uri: file:///<an empty directory>
telemetry:
  enabled: false
```

`<g>/ws` is that directory, and `<g>/home` and `<g>/tmp` were empty:

```sh
for target in top pair top pair; do   # the second round: all hits
  env -i HOME=<g>/home TMPDIR=<g>/tmp PATH=/usr/bin:/bin USER=nobody LANG=C \
    HEPH_CWD=<g>/ws HEPH_NO_SELF_UPDATE=1 HEPH_DISABLE_TELEMETRY=1 HEPH_NO_SESSION=1 \
    heph_darwin_arm64 run //recorded:$target
done
```

No key depends on the machine. The targets pass no variable of the host, and `path` is
in no key. `coreutils: false` also keeps the version of heph's own utilities out of the
keys, so a new version changes nothing here. A second run in another directory, with
another `HOME`, `USER`, `PATH` and `LANG`, had the same keys. The only exception was
`top`, whose dep `text` is random.

The files hold no path, user or host name. They do hold when they were written:
`created_at_nanos` in the manifests, `written_at` and the `v3.g…` names in
`cache.db`. The outputs' archives have owner 0 and time 0.
