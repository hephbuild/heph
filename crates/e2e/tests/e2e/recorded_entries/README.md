# Cache entries of a released heph

Written by `v1.0.0-alpha-build.675.4635+g0a5ff686` (`heph_darwin_arm64` of
`hephbuild/heph-artifacts-v1`, sha256
`dc8939d9a37bc61d04ecdc98bb5d47fc046961d2142f4e2e554159852a22af6d`), the newest
release with the key format `k3`, on 2026-12-27. `recorded_entries.rs` reads them:
no heph that writes `k4` keys may take one for its own.

**Never write these files again with a newer heph, and never edit them.** They
stand for what is in users' caches. A test that a new heph does not take an old
heph's entries for its own proves nothing on entries that the new heph wrote. If
a test here goes red, the engine changed: a moved key, or an entry that it no
longer reads. If that is on purpose, change what the test expects, not the
files. `workspace/` belongs to the recording: another `BUILD` has other keys.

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

No key depends on the machine. The targets pass no variable of the host, `path`
is in no key, and `coreutils: false` keeps the version of heph's own utilities
out too, so raising it moves nothing here. A second run in another directory,
with another `HOME`, `USER`, `PATH` and `LANG`, had the same keys, but for
`top`, whose dep `text` is random.

The files hold no path, user or host name. They do hold when they were written:
`created_at_nanos` in the manifests, `written_at` and the `v3.g…` names in
`cache.db`. The outputs' archives have owner 0 and time 0.
