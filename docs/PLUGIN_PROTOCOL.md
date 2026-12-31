# The plugin protocol

How heph and a loaded plugin talk, and how to add to it without breaking a plugin that is already built. How to write, install and release a plugin is in [PLUGINS.md](PLUGINS.md).

**The one rule:** what is on `origin/master` stays as it is, forever. You only add. A plugin that was built once keeps loading.

That is about built plugins, not about their source code. A new major version of the SDK may change its source surface, and an author who chooses to upgrade may have to edit code.

## How it is put together

| Layer | What it is | Where |
|---|---|---|
| C layer | sends bytes and object references to an object, and gets bytes back. Knows nothing about builds. Frozen | `crates/plugin-abi/include/`: `heph_plugin.h`, and `heph_plugin.rules.md` with who may call what from where |
| Handshake | each side says which protocol numbers and features it has. Frozen | `proto/protocol/hello.proto`, `crates/plugin-abi/src/agree` |
| Messages and ops | protobuf. A `service` is an object, an `rpc` is an op | `proto/protocol/*.proto`; the annotations in `options.proto`, the features in `features.proto` |
| heph's own types | each message to and from the types that heph and the SDK use | `crates/plugin-abi/src/convert` |
| Both ends | heph's side and the plugin's side | `crates/plugin-runtime`, `crates/plugin-sdk/src/serve` |

`gen` writes the Rust code for the messages, with `tools/protogen`. It is in no commit.

- **One number.** The protocol has one number. Each change that is merged takes the next one, and a line in `crates/plugin-abi/protocol/ledger.txt`: the number, a digest of what it adds, a title.
- **Features.** Each addition is a named feature: `run.attached`, say. It says which side has it, and what the other side does without it (its *fallback*).
- **Meeting.** Each side sends its numbers, their digests and its features. They use the highest number that both have with the same digest. A feature is on if its side lists it and that number is not below the feature's. Both work this out by themselves and compare the result in `create`, the first call. A plugin can say that it `needs` a feature of heph's; without it, the plugin does not load.
- **Each message is checked** as it leaves and as it arrives. A field that the other side does not know never gets there, and an unknown one fails the call.
- **Converters.** If a number changes the shape of something, a converter turns the old shape into the new and back. The side with the higher number runs it, so heph converts for an old plugin and a new plugin converts for an old heph.
- **heph's own code only knows the newest shape** (`pb`). The old ones (`wire`) are private to the session and the converters, so the engine never asks how old a plugin is. `tests/root/number_free_core_gate.rs` holds that.

## I want to add …

Each addition goes the same way. Only the first and the last step differ:

1. Change the schema and declare a feature with the next number (`since`), as shown below.
2. Say in `crates/plugin-abi/protocol/marks.txt` what each new message and field is for: see [Cache keys](#cache-keys). `cargo run -p protogen -- check` names each line that is missing. Mark a new message first: in one that is `display_only`, no field has a mark, though `check` asks for one until then. The lines are sorted.
3. Append a line to `crates/plugin-abi/protocol/ledger.txt`, with any digest: `2 0000000000000000 a target can give way to others`.
4. `cargo run -p protogen -- seal` writes the digest, and the file `tools/protogen/tests/number-2.lines`. Read that file: it is all that your number adds. Commit it.
5. `gen`. It refuses a ledger that is not sealed, so it comes after `seal`. In a shell that is older than the checkout it is an old `gen`: use `devenv shell -- gen`.
6. `cargo check --workspace --all-targets --keep-going` lists what has to know about it. Fix each place.
7. Run the tests of `protogen`, `plugin-abi`, `plugin-runtime`, `plugin-sdk` and `plugin-test-fixture`. Some fail until they know your addition:
   - any feature: a row in `REFUSED` or `SAME` of `crates/plugin-runtime/tests/library/features_off.rs`, and the counts there and in `all_off.rs`. Also a test in which heph speaks only the number before, and one in which the plugin does (`older` in `fixture/says.rs` is a plugin of number 1): `a_newer_runs_log_is_known_where_both_have_the_id` in `hooks.rs` has both. Then the feature is in `WITH_AN_OLDER_HEPH`;
   - a feature of heph's: a line in `protocol/heph.txt`, a constant in `plugin_sdk::heph`, and the names in `features.rs`;
   - an op: a scenario in `crates/plugin-test-fixture/tests/conformance` that calls it (`every_op.rs`), and one where its answer comes late (`late.rs`);
   - anything a scenario there says differently now: `HEPH_FIXTURE_UPDATE=1 cargo test -p plugin-test-fixture --test conformance` records it in `recorded/2/`, only the lines that differ from the number before. Read them. The scenarios are played at every number, and the recordings of the older ones never change: if one of those fails, heph does something else for plugins that are built.
8. [Pin a published build](#pinning-a-published-build) of the number before yours, if none is pinned.
9. `cargo run -p protogen -- check`, then `scripts/protocol-frozen.sh`.

If you change the schema again before the merge, repeat 4 and 5. If somebody else merges your number first, take the next one: change `since` and your ledger line, rename your `.lines` file, take over the merged line and file, and repeat 4 and 5.

### … a field

```proto
// features.proto
option (heph.declare) = {
  name: "target.low_priority"  since: 2  side: HEPH
  absent: { drop: {old_meaning: "the target waits its turn like every other"} }
  effect: "a target cannot give way to others"
};
// def.proto, in TargetDef, with the next free field number
bool low_priority = 15 [(heph.feature) = "target.low_priority"];
```

`side` is who has to understand it: here heph, since the plugin writes it. Choose the fallback by what is right for a side that never heard of the field:

- `drop`: the field is left out, and the other side does what it always did. `old_meaning` says why that is right.
- `refuse`: the one target or call that uses it fails, and says which side to upgrade. Take it when a run would come out differently without the field, or when the field is in the cache key. `protogen` refuses `drop` there.

In step 6 `src/convert` does not compile until you say how the field crosses. A field of a message that is new itself needs no feature.

**A plugin built last year** never sends it and never gets it. A new plugin on an old heph: the SDK leaves it out, or that target fails.

### … a value of an enum, or an arm of a `oneof`

As a field: `BLUE = 2 [(heph.value_feature) = "colour.blue"]` for a value, `(heph.feature)` for an arm. Take `refuse`. `drop` is only allowed in a message that is marked `display_only`, or for an arm of one that is marked `unset`. **A plugin built last year** never gets the value.

### … a method

An op that a component of a plugin can have is an *ability*. An author opts in, and heph never calls it on anyone else.

```proto
// features.proto
option (heph.declare) = {
  name: "driver.preflight"  since: 3  side: PLUGIN  scope: COMPONENT
  absent: { default: {reply: "{\"done\": false}"} }
  effect: "heph fetches a target's inputs before it knows whether the target has to run"
};
// driver.proto, in `service Driver`, with the next free id over all files
rpc Preflight(PreflightRequest) returns (PreflightReply) {
  option (heph.op) = { id: 66  kind: START  feature: "driver.preflight" };
}
```

With `default`, heph takes the stated reply and does not call the plugin. It has to be what heph did before. With `refuse`, the caller gets an `Absent` that it has to handle. Toward a plugin an op is `START` or `ONEWAY`, never `CALL`. It has a request and a reply message of its own, even if they are empty, so that fields can come later.

Then, in `crates/plugin-sdk/src/serve/driver.rs`, implement the generated trait `driver::Preflight` and list it: `type Abilities = With<driver::ability::Preflight>`. Where an author does without, `.without_preflight()` takes it off the entry (`source.rs` does that for `sign_in`). In `crates/plugin-runtime/src/components/driver.rs`, call `self.handle.preflight(…)`. Nothing there asks whether the plugin has it.

**A plugin built last year** is never called. heph uses the stated reply.

**The other way round,** an op that heph answers (`service Heph`, `Run`, `Executor`): a feature with `side: HEPH` and no `scope`. An author asks `cx.heph` for it, or lists it in `PluginDef::needs`, by a constant that you add to `plugin_sdk::heph`.

### … a kind of component

A feature `side: PLUGIN` with `drop`; an arm in `Component.kind` (`plugin.proto`) with a message for what it declares; a `service` with `(heph.object) = { name: "…"  exported_by: PLUGIN  kind: "<the feature>"  component: true }`. Then a module in `plugin-sdk/src/serve` and one in `plugin-runtime/src`, and a key in the manifest's `entries`. **A plugin built last year** has none. An old heph loads a new plugin without its components of that kind.

### … what a relay cannot just pass on

A host can be a relay: it passes a guest's messages on unread, also those of a protocol newer than itself. A message is what bytes and references to objects can say. If a feature needs more of what stands between heph and the guest, such as a C function or one file system on both sides, declare it with `link: true`. heph then has it off for a guest unless the relay lists it in `HostDecl.carries`. Without the mark a guest would have it on, and it would fail at its first use.

### … a function of the C layer

Only for what bytes cannot carry, such as an open file descriptor. Add one line at the **end** of a table in `heph_plugin.h` and its rules in `heph_plugin.rules.md`. In `crates/plugin-abi/src/capi`, `raw.rs` has the same table, and `tables.rs` says where the function goes (`PortFn`, `PortFns`, `added`). Declare a feature with `link: true` for each side that fills it. In `src/protocol/schema.rs`, `carries` says which feature needs the function and `crosses` over which links it works. Check with `tools/c-layer/run.sh`.

**A plugin built last year** has a shorter table. Its first word is its size, so heph sees that and never reads past the end. In C, `HEPH_HAS(heph_port_vt, vt, fd)` asks.

### … a change of meaning, or of shape

**Meaning:** never in place. Add a new thing beside the old one, as above. The old one keeps its meaning, and heph keeps doing it for old plugins, forever.

**Shape,** where each old value has exactly one new one and back (a bool `pty` that becomes a message `Terminal`): `(heph.until) = 4` on the old field and `(heph.since) = 4` on the new one, without a feature: it inherits the old one's. Write `crates/plugin-abi/src/revs/r0004.rs`, which implements the generated trait `Reshape0004` for `R0004`. A message without its two functions does not compile. `crates/plugin-abi/tests/toy/revs` has five to copy from. **A plugin built last year** goes on with the old shape and notices nothing.

What the converter does is recorded beside it, in `r0004.vectors`: messages, and what each becomes. The number's digest has the hash of that file, so nobody can change by accident how a merged number is converted. After steps 1 to 3 above, in place of 4 and 5:

1. `cargo run -p protogen -- seal`, then `gen`. `seal` says `left:` for the vectors and the tests of the converter, which are not there yet. Now `src/protocol/generated/reshapes.rs` has the trait, with the functions that you have to write.
2. Write `r0004.rs`, with `use crate::protocol::{reshapes::Reshape0004, wire};`, and add `pub mod r0004;` and `pub use r0004::R0004;` to `revs/mod.rs`. In the same file, write its examples: `#[cfg(test)] pub fn examples(to: &mut Recording)`. For a changed message, `to.message(older, newer)`; for an op, `to.inbound`, `to.outbound` or `to.removed` (`src/vectors/record.rs`; `crates/plugin-abi/tests/toy/vectors.rs` has one of each). Give each old value, the field left out, and each thing that the converter refuses. What no example shows can still change unnoticed. An example has only features of the numbers before. Its two tests are in the file too: `down_up_is_identity` and `up_down_is_identity`, as in `r0002.rs`. The examples record what the converter does, and these say that nothing is lost on the way.
3. List it in `CONVERTERS` of `src/protocol/converters_tests.rs`: `(4, revs::r0004::examples)`.
4. Fix what does not compile any more, as in step 6 above: heph's own code goes over to the new shape.
5. `HEPH_VECTORS_UPDATE=1 cargo test -p plugin-abi --lib converters` writes `r0004.vectors`. Read it: this is what stays forever.
6. `cargo run -p protogen -- seal` once more, for the hash, and `gen`. Commit the vectors with the rest, and go on with step 7 above.

If you change the converter or its examples before the merge, repeat 5 and 6.

A new shape may bring one feature of the same number, such as `FailureLog.fill_id` of number 2. Below the number that feature is off, and its fallback takes the field out before `down` runs. So let `down` refuse a message that still has it. No example can show this, so give it a test of its own: `r0002.rs` has one.

## What is never allowed

| Never | What stops you |
|---|---|
| change or remove anything merged: a field's type, name or number, an op, a feature, its fallback, a digest | `protogen seal` and `check`; `scripts/protocol-frozen.sh` compares with `origin/master` |
| revert a merged number | the same. Stop using what it added, or reshape it back with the next number |
| change what a merged converter does | the test `protocol::converters_tests`; if its vectors are edited too, `protogen check` and `scripts/protocol-frozen.sh` |
| edit the source of an old plugin, or the defs it gives: `number_N.rs` and `number_N.json` in `crates/plugin-runtime/tests/old_sources` | `scripts/protocol-frozen.sh`, once number N is merged. If the source no longer compiles or gives another def, the change in heph or in the SDK is wrong |
| add a converter without vectors or without its two tests, or vectors without a converter | `protogen check` |
| add without a feature, or two features with one number | `protogen check` |
| change `hello.proto`, or anything in the C layer but the end of a table | `scripts/protocol-frozen.sh`, `tests/root/hello_gate.rs`, `tools/c-layer/run.sh` |
| take a feature away from heph, raise the lowest number it speaks, or need something of every plugin | the tests over `protocol/heph.txt` |
| refuse what an old plugin may send, or lower a limit | `protocol/limits.txt` says for each which way it may go |

The commands of `cargo run -p protogen --`: `check` checks the schema, the marks and the ledger; `lines 2` prints what number 2 adds; `seal` and `generate` (which `gen` runs) write; `frozen <tree>` is what `protocol-frozen.sh` runs. CI runs that script on a pull request that touches what it holds (the `Protocol frozen` check). To run it yourself, `git fetch origin` first. `protocol/exceptions.txt` is for a break that the owner has decided. Nobody else adds a line.

To see what a plugin does with an older heph, start heph with `HEPH_PROTOCOL_MAX=2`, or with `HEPH_PROTOCOL_WITHOUT=run.attached`. heph reads both once, before it loads any plugin, and does not start with a value it cannot use.

## Pinning a published build

`crates/bin-e2e/fixtures/plugins.lock` names published builds, one file per line: `r<N> <url> sha256=<hex>`, where N is the newest number that the build speaks. Two tests of `crates/bin-e2e` use them, for each number that is there:

- `old_plugins` runs the pinned plugins in this tree's heph. They have to give what they give in the pinned heph, cache keys included.
- `old_hephs` runs a plugin that is built with this tree's SDK, the test cdylib, in the pinned heph.

Neither needs the source of a pinned plugin, so a plugin can be in any repository. Which numbers a plugin speaks comes with the SDK, so its author has nothing of this to test.

**The pull request that adds number N + 1 pins number N.** `scripts/protocol-frozen.sh` fails without it. Nothing has to be done after a release.

1. Take the first release of heph that `master` published with number N, in `hephbuild/heph-artifacts-v1`, and wait until it says "complete". Never take one of a pull request's build.
2. Take at least one plugin whose newest number is N, from any repository's releases. For one that is not pinned yet, `crates/bin-e2e/tests/common/pins.rs` needs its options, a workspace and its targets.
3. Add a line for each file: heph for every platform, and of each plugin the manifest and the library for every platform. The hash is that of what you downloaded, and it must be the one that the manifest states.

Lines are never changed or removed, and a pinned release must stay: don't delete it, and don't re-run the CI run that made it, which would replace its files.

If heph gives an old plugin's target another key on purpose, `old_plugins` fails for that target. Say so in the pull request, and leave its key out of the comparison.

## Cache keys

**Never in a key:** the protocol's number, a digest, the hello, which features are on, how old the plugin is. Rebuilding a plugin moves no key, unless its driver computes another `def_hash`. Nor does the host that a plugin runs on: a guest's driver answers for its own `def_hash`, as every driver does.

**In the key:** what `protocol/marks.txt` calls `keyed`, such as `TargetDef.def_hash`, `Input.origin_id` and `Input.mode`. `crates/engine/src/engine/meta.rs` computes it, and `meta/tests/protocol_key.rs` changes each field in turn and fails where a mark is wrong. Its table `IN_NO_KEY` has the few that are marked `keyed` because they decide what is stored or served, and that move no key.

| Mark | Says |
|---|---|
| `identity`, on a message | it carries a target's identity, so each field is `keyed` or `not_keyed` |
| `no_key`, with a reason | heph folds nothing of the message itself into a key |
| `display_only` | it is only shown |
| `run_sees`, with a reason | no key holds the field, but a run can tell. The reason says who puts it in the key, usually the driver in `def_hash` |
| `run_unseen`, with a reason | no run can tell, so `drop` is fine |

**What stays with the driver.** heph holds none of these in a key, and a run can see each, so a driver whose output depends on one hashes it into `def_hash`: that an unhashed input exists, what a `${runtime_read://…}` names, that an input is there whose target is transparent and has no members, and `staging` left unsaid against `COPIED`. [CACHE_KEYS.md](CACHE_KEYS.md#what-stays-with-the-driver) has the whole list.

A new `keyed` field takes `refuse`: a heph that cannot compute the key has to turn the target down. It goes into the key only where it is set, so that no other target's key moves. A `keyed` field is never reshaped.
