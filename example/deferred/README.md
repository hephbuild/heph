# Deferred values

Run it:

```bash
heph run //deferred:image
heph inspect hashin //deferred:image     # bda27f9cec08eb6f

echo "anything" >> deferred/notes
heph inspect hashin //deferred:image     # unchanged — the producer re-ran, the value did not move

echo "1.5.0" > deferred/version
heph inspect hashin //deferred:image     # 793e79ba462c87de — moved
```

## What to read for

**The value is in one place.** Only `//deferred:version` knows what the version is.
`//deferred:image` names it with `${read://deferred:version}` and holds no copy. There
is no second file to keep in sync, so the two cannot become different.

**The key comes from what the value was derived from, not from the string.** The two
`inspect hashin` runs above show this, and no other build system can express it.
Bazel, Gradle, Buck2, Pants and Nix all pass a computed value across the boundary as a
bare string, so the producer never becomes a node. The cache key then has only two
choices. It can hash the string and invalidate too much, or leave the string out and
accept stale results. Each of these systems also has to re-run the producer eagerly on
*every* build. That is why each of them documents some version of *"only use fast
commands here."*

Here the producer declares `version` and `notes` as deps. An edit of `notes` re-runs
the producer, gives the same bytes and invalidates nothing. An edit of `version`
changes the value, and the consumer misses the cache.

**The def stays pure.** `heph inspect def //deferred:image` shows the *reference*, not
the value. So `query` and `inspect` never trigger a build, cycle detection still works
at parse, and evaluation never waits for a build. Nix has exactly that last problem
with import-from-derivation (IFD), which nixpkgs forbids. This feature is like IFD,
but with the recursion limited to one level.

**Both `bash` and `exec` targets take a reference, and the argument decides what is
one.** heph treats a `${…}` as a reference only when an absolute address follows the
kind:

- `${src:0:3}` and `${FOO:-d}` stay bash.
- `${read://a:b}` is an arithmetic error or `""` in bash, so no bash script uses it.
- `$$` is not `${`, so `echo tmp.$$` still prints a PID.

One thing *does* depend on the shell: heph substitutes, and does not quote.
`//deferred:image` is `bash`, and heph puts the value into a shell program.
`//deferred:version-copy` is `exec`, and heph gives a path to `cp` as one argv
element, which nothing parses. The two targets show that difference.

## Two kinds

`${read://x:y}` is the producer's **contents**. `${src://x:y}` is the sandbox **path**
of its artifact. `//deferred:version-copy` uses the second kind, because `cp` needs a
file to copy and not a value:

```bash
heph run //deferred:version-copy
```

`$SRC_<GROUP>` cannot do this. Its expansion needs a shell, and an `exec` target has
none. With `${src:}`, heph itself puts the dep's path into the argv.

Both kinds are hashed edges. `${src:}` also stages the bytes. Unlike a `deps` entry,
it does *not* import the producer's `transitive` environment. This is on purpose: a
path expression asks only for a path. Both kinds can name an output group, as in
`${src://tools:cli|bin}`, for a producer that emits more than one file.

## What is refused

There are two commented-out targets at the bottom of the BUILD file. Uncomment the
first, `no`, and heph says where the value belongs. The second, `also-ok`, works. It
shows a reference in a `bash` target.

A reference never changes which targets *exist*, only what a target does. So heph
rejects it in `deps`, `tools`, `runner`, `out`, `name`, a glob and an address filter.
This holds for every driver, because the shared string decoder does the check, and not
a flag on each field.

heph does not touch an unknown `${…}` kind, so `${FOO:-default}` and every other shell
construct still works in a deferrable field. There is no `${env:NAME}`, on purpose,
because it is legal bash (`${var:offset}`). To get such a value, combine a `pass_env`
producer with `${read:}`. That keeps the variable's *name* in the cache key, and
`inspect deps` can show the producer.

`docs/DEFERRED_VALUES.md` explains the mechanism and the two hashes. It also has the
config, label or credential test. That test decides whether a value belongs in
`${read:}`, in `${runtime_read:}` or in a credential.
