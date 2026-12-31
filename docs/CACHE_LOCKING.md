# Cache locks and cleanup

A cached revision is one `(addr, hashin)`: a manifest and the blobs it names.
Many heph processes can share one home. This page says what they lock, what they
wait for, and when heph deletes old blobs. The code is in
`crates/engine/src/engine`: `result_lock.rs`, `build_cycle.rs`, `home_lock.rs`
and `superseded.rs`. [CACHE_COMPRESSION.md](CACHE_COMPRESSION.md) describes the
names of the blobs.

## Locks

- The **gateway** is exclusive, one per target. A build holds it from before it
  runs until its outputs are stored. A delete holds it while it deletes. So
  heph builds one target once at a time, whatever the revision.
- The **read lock** is shared, one per revision. A run holds it while it uses
  the revision's outputs. It means "do not delete" and nothing else.

A rebuild (`--force`, a stale entry) takes only the gateway. It stores its blobs
under fresh names and replaces the manifest last. So a run that reads the old
blobs keeps them, and the rebuild never waits for readers.

An entry is stale when a host path it declares is gone, or when it is past its
`max_age_local`. A stale entry loses its manifests before the rebuild starts,
forced or not. Its blobs stay for the runs that read them. The manifests must go
first, because a rebuild may bring the host path back long before it is done, or
bring it back and then fail. The old entry would then count as a hit again.

Nothing waits for a reader while it holds a lock. `heph tool gc` skips a
revision that is being read. `heph tool clean` waits for the readers of a
revision, and holds no lock while it waits.

A target can have a dep with `cache.key_on = "inputs"`. That dep must have run
here before the target runs or hands out files
([CACHE_KEYS.md](CACHE_KEYS.md)). While the dep runs, heph holds neither the
gateway of the target nor its read lock. After a miss, heph then takes the
gateway again and looks in the cache once more. After a hit, heph builds the
target again if the entry was cleaned meanwhile.

### Loops

A build holds its target's gateway while it builds what only its run needs:

- its unhashed deps (`runtime_deps`, `${runtime_read://…}`);
- the targets that its credentials are fetched with.

Those can lead back to the target. Two processes that enter such a loop at
different targets each hold the gateway the other waits for. Neither can see the
other's graph. So a build walks what is below those deps and credentials before
it takes the gateway, and refuses a loop with a cycle error.

A loop through a credential source that does not apply here is not an error.
heph refuses a loop of hashed deps earlier, while it computes the key.

## Cleanup

The blobs a rebuild replaced are **superseded**: they are still stored, but no
manifest names them. A run that resolved the old manifest may still have to stage
them, and it does not hold the read lock all that time. So a run holds a shared
lock over the whole home (`<home>/lock/resolve.lock`) while it resolves targets.

heph deletes superseded blobs at two points, and never while their revision is
being read or built:

- **After the run that rebuilt**, only when nothing on the home is resolving.
  heph tries twice, then leaves them. A `heph run` of a server counts as
  resolving until it exits.
- **By `heph tool gc`**, which does the same for every revision. When something
  is resolving, it still deletes the superseded blobs of a revision that was
  last rebuilt over a day ago.

The day counts from that rebuild, not from when a blob was written. This has
three results:

- A run that started under a day ago loses nothing.
- A longer resolution that has yet to stage such a blob can fail with a
  `RevisionChangedError` ("changed or was removed by another heph process …
  re-run"). It never gets wrong bytes.
- While a server runs, a target rebuilt daily keeps its superseded blobs. They
  go when `heph tool gc` runs with nothing resolving.

Ctrl-C and a `--fail-fast` stop skip the cleanup after a run. The next rebuild of
that revision, or the next `heph tool gc`, deletes what is left.

`heph tool gc` says how many replaced outputs it freed, and in how many cache
entries it left some.

Neither `heph tool gc` nor `heph tool clean` deletes an entry whose manifest it
cannot read, such as the entry of a newer heph. It cannot tell what the entry
holds. The user asked `clean` to delete the entry, so `clean` says which one it
kept and exits non-zero.

heph deletes nothing on a remote cache. Its blobs are named by their digest and
never overwritten, so the blobs of a replaced manifest stay there. Nothing
depends on removing them: a lifecycle rule on the bucket only bounds its size.
It is safe to expire objects by age. A blob that is gone is a miss, and heph
builds the target again.

## Limits

Runs cannot wait on each other forever only if every heph process on the home
has these rules. Even then, three cases remain, which
[issue 875](https://github.com/hephbuild/heph/issues/875) tracks. In the first
two, neither process has the whole loop in its own graph. In the third, neither
process checks the loop:

- Two runs loaded different BUILD files, because an edit between their starts
  reversed an unhashed edge.
- Two runs have environments that pick different sources of a credential.
- A loop goes through a credential, and a provider builds a target to answer a
  `get`. The walk below the credential can then wait for the same build that is
  being checked, so that build goes on without the walk. If that happens in both
  processes, for different targets of the loop, no build refuses the loop.

Ctrl-C on either run frees the other.

An older heph on the same home knows neither the home lock nor the fresh names:

- It can fail with a not-found error or a `RevisionChangedError` when a newer
  heph deletes or replaces what it resolved.
- It may rebuild a target instead of pulling the blobs of an entry that a newer
  heph mirrored from a remote.
- Its `gc` and `clean` leave replaced blobs behind. A newer `heph tool gc`
  deletes them, except large ones of a target with no other cache entry. Those
  wait for the target's next build.
- The entries it wrote before it knew host paths declare none. So a newer heph
  cannot tell that a path they need is gone.
- It still rebuilds its own blobs in place. With a target whose output is not
  reproducible, that can lead to wrong bytes in three cases:
  - it is killed in the middle of a rebuild;
  - a pull it cancelled lands late, over its rebuild;
  - its `in_place` fixpoint reads its source again after a newer heph rebuilt it.

Upgrade every heph that shares a home together.
