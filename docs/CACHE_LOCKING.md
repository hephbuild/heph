# Cache locks and cleanup

A cached revision is one `(addr, hashin)`: a manifest and the blobs it names.
Many heph processes can share one home, so this page says what they lock, what
they wait for, and when old blobs go. The code is in
`crates/engine/src/engine`: `result_lock.rs`, `build_cycle.rs`, `home_lock.rs`
and `superseded.rs`. Blob names are in
[CACHE_COMPRESSION.md](CACHE_COMPRESSION.md).

## Locks

- The **gateway** is exclusive, one per target. A build holds it from before it
  runs until its outputs are stored, and a delete holds it while it deletes. So
  one target is built once at a time, whichever revision it is.
- The **read lock** is shared, one per revision. A run holds it while it uses
  the revision's outputs. It means "do not delete" and nothing else.

A rebuild (`--force`, a stale entry) takes only the gateway. It stores its blobs
under fresh names and replaces the manifest last, so whoever reads the old
blobs keeps them, and the rebuild never waits for readers.

A stale entry (a host path it declares is gone, or it is past its
`max_age_local`) loses its manifests before the rebuild starts, forced or not.
Its blobs stay for whoever reads them. A rebuild may bring the host path back
long before it is done, or fail after it did, and the old entry would pass for
a hit again.

Nothing waits for a reader while it holds a lock. `heph tool gc` skips a
revision that is being read. `heph tool clean` waits for its readers, holding
nothing while it does.

A target keyed over a dep with `cache.key_on = "inputs"` needs that dep to have
run here before it runs or hands out files
([CACHE_KEYS.md](CACHE_KEYS.md)). That run happens with the target's gateway
and its read released. A miss then takes the gateway again and looks once more,
and a hit that was cleaned meanwhile is built again.

### Loops

A build holds its target's gateway while it builds what only its run needs: its
unhashed deps (`runtime_deps`, `${runtime_read://…}`) and what its credentials
are fetched with. If those lead back to the target, two processes that enter
the loop at different targets each hold the gateway the other waits for, and
neither can see the other's graph. So a build walks what is below those deps
and credentials before it takes the gateway, and refuses a loop with a cycle
error. A loop through a credential source that does not apply here is not an
error. A loop of hashed deps is refused earlier, while the key is computed.

## Cleanup

The blobs a rebuild replaced are **superseded**: still stored, named by no
manifest. A run that resolved the old manifest may still have to stage them, and
it does not hold the read lock all that time. So a run holds a lock over the
whole home (`<home>/lock/resolve.lock`), shared, while it resolves targets.
Superseded blobs are deleted at two points, never while their revision is being
read or built:

- **After the run that rebuilt**, only when nothing on the home is resolving. It
  tries twice, then leaves them. A `heph run` of a server counts as resolving
  until it exits.
- **By `heph tool gc`**, which does the same for every revision. When something
  is resolving, it still deletes the superseded blobs of a revision that was
  last rebuilt over a day ago. The day counts from that rebuild, not from when a
  blob was written, so a run that started under a day ago loses nothing. A
  longer resolution that has yet to stage such a blob can fail with a
  `RevisionChangedError` ("changed or was removed by another heph process …
  re-run"). It never gets wrong bytes. Beside a server, a target rebuilt daily
  keeps its superseded blobs until `heph tool gc` runs with nothing resolving.

Ctrl-C and a `--fail-fast` stop skip the cleanup after a run. What is left goes
with the next rebuild of that revision, or the next `heph tool gc`.

`heph tool gc` says how many replaced outputs it freed, and in how many cache
entries it left some.

Neither `heph tool gc` nor `heph tool clean` deletes an entry whose manifest it
cannot read, such as a newer heph's: it cannot tell what the entry holds. `clean`
was asked to delete it, so it says which one it kept and exits non-zero.

heph deletes nothing on a remote cache. Its blobs are named by their digest and
never overwritten, so the blobs of a replaced manifest stay there. Nothing
depends on removing them: a lifecycle rule on the bucket only bounds its size.
Expiring by age is safe, since a blob that is gone is a miss and the target is
built again.

## Limits

Runs cannot wait on each other forever only if every heph process on the home
has these rules. Three cases remain even then
([#875](https://github.com/hephbuild/heph/issues/875)). In the first two,
neither process has the whole loop in its own graph. In the third, neither
checks it:

- two runs that loaded different BUILD files, when an edit between their starts
  reversed an unhashed edge;
- two runs whose environments pick different sources of a credential;
- a loop through a credential, when a provider builds a target to answer a
  `get`. The walk below the credential can then wait for the very build that is
  being checked, so that build goes on without the walk. If that happens in both
  processes, for different targets of the loop, no build refuses it.

Ctrl-C on either run frees the other.

An older heph on the same home knows neither the home lock nor the fresh names:

- it can fail with a not-found error or a `RevisionChangedError` when a newer
  one deletes or replaces what it resolved;
- it may rebuild a target instead of pulling the blobs of an entry a newer one
  mirrored from a remote;
- its `gc` and `clean` leave replaced blobs behind. A newer `heph tool gc`
  deletes them, except large ones of a target with no other cache entry, which
  wait for the target's next build;
- the entries it wrote before it knew host paths declare none, so a newer one
  cannot tell that a path they need is gone;
- it still rebuilds its own blobs in place. With a target whose output is not
  reproducible, that can lead to wrong bytes in three cases: it is killed in the
  middle of a rebuild; a pull it cancelled lands late, over its rebuild; or its
  `in_place` fixpoint reads its source again after a newer heph rebuilt it.

Upgrade every heph that shares a home together.
