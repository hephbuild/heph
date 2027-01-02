# The plugin protocol

This doc says how heph and a loaded plugin exchange messages, and how to add to the protocol without breaking a plugin that is already built. How to write, install and release a plugin is in [PLUGINS.md](PLUGINS.md).

**The one rule:** what is on `origin/master` stays as it is, forever. You only add. A plugin that was built once keeps loading.

The rule is about built plugins, not about their source code. A new major version of the SDK may change its source API. An author who chooses to upgrade may then have to edit code.

## How it is put together

| Layer | What it is | Where |
|---|---|---|
| C layer | sends bytes and object references to an object, and gets bytes back. Knows nothing about builds. Frozen | `crates/plugin-abi/include/`: `heph_plugin.h`, and `heph_plugin.rules.md`, which says who may call what from where |
| Handshake | each side says which protocol numbers and features it has. Frozen | `proto/protocol/hello.proto`, `crates/plugin-abi/src/agree` |
| Messages and ops | protobuf. A `service` is an object, an `rpc` is an op | `proto/protocol/*.proto`; the annotations in `options.proto`, the features in `features.proto` |
| heph's own types | each message to and from the types that heph and the SDK use | `crates/plugin-abi/src/convert` |
| Both ends | heph's side and the plugin's side | `crates/plugin-runtime`, `crates/plugin-sdk/src/serve` |

`gen` writes the Rust code for the messages, with `tools/protogen`. That code is in no commit.

- **One number.** The protocol has one number. Each change that is merged takes the next number, and a line in `crates/plugin-abi/protocol/ledger.txt`: the number, a digest of what it adds, a title.
- **Features.** Each addition is a named feature, for example `run.attached`. The feature says which side has it, and what the other side does without it (its *fallback*).
- **Handshake.** Each side sends its numbers, their digests and its features.
  - The sides use the highest number that both have with the same digest.
  - A feature is on if its side lists it and that number is not below the feature's.
  - Each side computes this by itself. They compare the result in `create`, the first call.
  - A plugin can say that it `needs` a feature of heph's. Without that feature, the plugin does not load.
- **Each message is checked** when it leaves and when it arrives. A field that the other side does not know is never sent to it, and an unknown field fails the call.
- **Converters.** If a number changes the shape of something, a converter turns the old shape into the new one and back. The side with the higher number runs it. So heph converts for an old plugin, and a new plugin converts for an old heph.
- **heph's own code only knows the newest shape** (`pb`). The old shapes (`wire`) are private to the session and the converters, so the engine never asks how old a plugin is. `tests/root/number_free_core_gate.rs` enforces that.

## I want to add …

Each addition takes the same steps. Only the first and the last step differ:

1. Change the schema and declare a feature with the next number (`since`), as shown below.
2. Say in `crates/plugin-abi/protocol/marks.txt` what each new message and field is for: see [Cache keys](#cache-keys). `cargo run -p protogen -- check` names each line that is missing. Mark a new message first. In a message that is `display_only`, no field has a mark, but `check` asks for one until the message is marked. The lines are sorted.
3. Append a line to `crates/plugin-abi/protocol/ledger.txt`, with any digest: `2 0000000000000000 a target can give way to others`.
4. Run `cargo run -p protogen -- seal`. It writes the digest, and the file `tools/protogen/tests/number-2.lines`. Read that file: it is all that your number adds. Commit it.
5. Run `gen`. It refuses a ledger that is not sealed, so it comes after `seal`. A shell that is older than the checkout has an old `gen`. There, use `devenv shell -- gen`.
6. Run `cargo check --workspace --all-targets --keep-going`. It lists the places that have to know about the addition. Fix each place.
7. Run the tests of `protogen`, `plugin-abi`, `plugin-runtime`, `plugin-sdk` and `plugin-test-fixture`. Some fail until they know your addition:
   - Any feature needs:
     - a row in `REFUSED` or `SAME` of `crates/plugin-runtime/tests/library/features_off.rs`, and the counts there and in `all_off.rs`;
     - a test in which heph speaks only the number before, and one in which the plugin does. `older` in `fixture/says.rs` is a plugin of number 1. `a_newer_runs_log_is_known_where_both_have_the_id` in `hooks.rs` has both tests. Then the feature is in `WITH_AN_OLDER_HEPH`.
   - A feature of heph's needs a line in `protocol/heph.txt`, a constant in `plugin_sdk::heph`, and the names in `features.rs`.
   - An op needs a scenario in `crates/plugin-test-fixture/tests/conformance` that calls it (`every_op.rs`), and one where its answer comes late (`late.rs`).
   - If your addition changes what a scenario there says, record it: `HEPH_FIXTURE_UPDATE=1 cargo test -p plugin-test-fixture --test conformance`. This writes to `recorded/2/` only the lines that differ from the number before. Read them. The test runs the scenarios at every number, and the recordings of the older numbers never change. If one of those fails, heph behaves differently for plugins that are already built.
8. [Pin a published build](#pinning-a-published-build) of the number before yours, if none is pinned.
9. Run `cargo run -p protogen -- check`, then `scripts/protocol-frozen.sh`.

If you change the schema again before the merge, repeat 4 and 5.

If somebody else merges your number first, take the next one. Change `since` and your ledger line, and rename your `.lines` file. Add the merged ledger line and the merged file to your branch, and repeat 4 and 5.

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

`side` is the side that has to understand the field. Here it is heph, because the plugin writes the field. Choose the fallback that is right for a side that does not know the field:

- `drop`: the field is left out, and the other side does what it always did. `old_meaning` says why that is right.
- `refuse`: only the target or call that uses the field fails, and the error says which side to upgrade. Use `refuse` when a run would give a different result without the field, or when the field is in the cache key. `protogen` refuses `drop` there.

In step 6, `src/convert` does not compile until you say how to convert the field. A field of a message that is itself new needs no feature.

**A plugin built last year** never sends the field and never gets it. When a new plugin runs on an old heph, the SDK leaves the field out, or that target fails.

### … a value of an enum, or an arm of a `oneof`

Do the same as for a field. Write `BLUE = 2 [(heph.value_feature) = "colour.blue"]` for a value, and `(heph.feature)` for an arm. Use `refuse`. `drop` is only allowed in a message that is marked `display_only`, or for an arm of one that is marked `unset`. **A plugin built last year** never gets the value.

### … a method

An op that a component of a plugin can have is an *ability*. An author opts in to it, and heph never calls it on a component that did not.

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

With `default`, heph takes the stated reply and does not call the plugin. The reply has to be what heph did before. With `refuse`, the caller gets an `Absent` that it has to handle. An op that heph calls on a plugin is `START` or `ONEWAY`, never `CALL`. It has a request and a reply message of its own, even if they are empty, so that fields can come later.

Then connect both ends:

- In `crates/plugin-sdk/src/serve/driver.rs`, implement the generated trait `driver::Preflight` and list it: `type Abilities = With<driver::ability::Preflight>`. For an author who does not use the ability, `.without_preflight()` removes it from the entry (`source.rs` does that for `sign_in`).
- In `crates/plugin-runtime/src/components/driver.rs`, call `self.handle.preflight(…)`. Nothing there asks whether the plugin has it.

**A plugin built last year** is never called. heph uses the stated reply.

`runner.network` of number 5 and `runner.start` of number 6 are examples. With the first, heph asks an exec runner on which machine its commands run. The stated reply is `unknown`, so the targets of an older runner do not get the CA certificates added to this machine, as before. With the second, heph starts the runner's environment before it asks. The stated reply is empty, and heph goes on without a start.

**In the other direction,** heph answers the op (`service Heph`, `Run`, `Executor`). Declare a feature with `side: HEPH` and no `scope`. Add a constant for it to `plugin_sdk::heph`. With that constant, an author asks `cx.heph` for the feature, or lists it in `PluginDef::needs`.

### … a kind of component

Add to the schema:

- a feature `side: PLUGIN` with `drop`;
- an arm in `Component.kind` (`plugin.proto`), with a message for what the component declares;
- a `service` with `(heph.object) = { name: "…"  exported_by: PLUGIN  kind: "<the feature>"  component: true }`.

Then add a module in `plugin-sdk/src/serve` and one in `plugin-runtime/src`, and a key in the manifest's `entries`. **A plugin built last year** has no component of that kind. An old heph loads a new plugin without its components of that kind.

### … what a relay cannot just pass on

A host can be a relay. It passes a guest's messages on and does not read them, also those of a protocol newer than itself. A message can hold only bytes and references to objects. A feature can need more from the link between heph and the guest, such as a C function, or one file system on both sides. Declare such a feature with `link: true`. heph then turns it off for a guest, unless the relay lists it in `HostDecl.carries`. Without `link: true`, the feature would be on for a guest and would fail at its first use.

### … something that no message holds

A plugin can write a file that heph reads, and an older heph can refuse its newest format. Declare a feature with `absent: { marker: {} }`. No field and no op carries it, so each side has to ask for it. Its comment in `features.proto` says exactly what the other side can rely on.

`runner_json.recorded_env` of number 4 is the example. It says which fields heph reads in a `runner.json`. A plugin writes them only if `cx.heph` has the feature, and the older format otherwise. **A plugin built last year** never asks, and writes what it always did.

### … a function of the C layer

Add one only for what bytes cannot carry, such as an open file descriptor.

- Add one line at the **end** of a table in `heph_plugin.h`, and its rules in `heph_plugin.rules.md`.
- In `crates/plugin-abi/src/capi`, `raw.rs` has the same table, and `tables.rs` says where the function goes (`PortFn`, `PortFns`, `added`).
- Declare a feature with `link: true` for each side that fills the function.
- In `src/protocol/schema.rs`, `carries` says which feature needs the function, and `crosses` says over which links it works.
- Check with `tools/c-layer/run.sh`.

**A plugin built last year** has a shorter table. The first word of the table is its size, so heph sees that and never reads past the end. In C, `HEPH_HAS(heph_port_vt, vt, fd)` tells whether the table has the function.

### … a change of meaning, or of shape

**Meaning:** never change it in place. Add a new thing beside the old one, as above. The old one keeps its meaning, and heph keeps doing it for old plugins, forever.

**Shape:** you can change it where each old value has exactly one new value, and each new value exactly one old value. An example is a bool `pty` that becomes a message `Terminal`. Put `(heph.until) = 4` on the old field and `(heph.since) = 4` on the new one. The new field has no feature of its own, because it inherits that of the old field. Write `crates/plugin-abi/src/revs/r0004.rs`, which implements the generated trait `Reshape0004` for `R0004`. A message without its two functions does not compile. `crates/plugin-abi/tests/toy/revs` has five converters to copy from. **A plugin built last year** continues with the old shape and sees no difference.

`r0004.vectors`, beside the converter, records what the converter does: messages, and what each becomes. The number's digest has the hash of that file, so nobody can change by accident how a merged number is converted. After steps 1 to 3 above, do these steps instead of 4 and 5:

1. Run `cargo run -p protogen -- seal`, then `gen`. `seal` says `left:` for the vectors and the tests of the converter, which do not exist yet. After this step, `src/protocol/generated/reshapes.rs` has the trait, with the functions that you have to write.
2. Write `r0004.rs`, with `use crate::protocol::{reshapes::Reshape0004, wire};`, and add `pub mod r0004;` and `pub use r0004::R0004;` to `revs/mod.rs`. In `r0004.rs`, also write:
   - Its examples: `#[cfg(test)] pub fn examples(to: &mut Recording)`. For a changed message, use `to.message(older, newer)`. For an op, use `to.inbound`, `to.outbound` or `to.removed` (`src/vectors/record.rs`). `crates/plugin-abi/tests/toy/vectors.rs` has one of each. Give each old value, the field left out, and each thing that the converter refuses. If no example shows a behaviour, it can still change and no test fails. An example has only features of the numbers before.
   - Its two tests: `down_up_is_identity` and `up_down_is_identity`, as in `r0002.rs`. The examples record what the converter does, and these tests prove that a conversion loses nothing.
3. List it in `CONVERTERS` of `src/protocol/converters_tests.rs`: `(4, revs::r0004::examples)`.
4. Fix what no longer compiles, as in step 6 above. heph's own code must use the new shape.
5. Run `HEPH_VECTORS_UPDATE=1 cargo test -p plugin-abi --lib converters`. It writes `r0004.vectors`. Read that file: it is what stays forever.
6. Run `cargo run -p protogen -- seal` again, for the hash, and `gen`. Commit the vectors with the rest, and continue with step 7 above.

If you change the converter or its examples before the merge, repeat 5 and 6.

A new shape may bring one feature of the same number, such as `FailureLog.fill_id` of number 2. Below that number the feature is off, and its fallback removes the field before `down` runs. So make `down` refuse a message that still has the field. No example can show this, so give it a test of its own: `r0002.rs` has one.

## What is never allowed

| Never | What stops you |
|---|---|
| change or remove anything merged: a field's type, name or number, an op, a feature, its fallback, a digest | `protogen seal` and `check`; `scripts/protocol-frozen.sh` compares with `origin/master` |
| revert a merged number | the same. Instead, stop using what it added, or change the shape back with the next number |
| change what a merged converter does | the test `protocol::converters_tests`; if its vectors are edited too, `protogen check` and `scripts/protocol-frozen.sh` |
| edit the source of an old plugin, or the defs it gives: `number_N.rs` and `number_N.json` in `crates/plugin-runtime/tests/old_sources` | `scripts/protocol-frozen.sh`, once number N is merged. If the source no longer compiles or gives another def, the change in heph or in the SDK is wrong |
| add a converter without vectors or without its two tests, or vectors without a converter | `protogen check` |
| add without a feature, or two features with one number | `protogen check` |
| change `hello.proto`, or anything in the C layer except the end of a table | `scripts/protocol-frozen.sh`, `tests/root/hello_gate.rs`, `tools/c-layer/run.sh` |
| take a feature away from heph, raise the lowest number it speaks, or need something of every plugin | the tests over `protocol/heph.txt` |
| refuse what an old plugin may send, or lower a limit | `protocol/limits.txt` says for each limit in which direction it may change |

`cargo run -p protogen --` has these commands:

- `check` checks the schema, the marks and the ledger.
- `lines 2` prints what number 2 adds.
- `seal` and `generate` (which `gen` runs) write files.
- `frozen <tree>` is what `protocol-frozen.sh` runs.

CI runs `protocol-frozen.sh` on a pull request that touches what the script checks (the `Protocol frozen` check). To run it yourself, run `git fetch origin` first. `protocol/exceptions.txt` is for a break that the owner has decided. Nobody else adds a line.

To see what a plugin does with an older heph, start heph with `HEPH_PROTOCOL_MAX=2`, or with `HEPH_PROTOCOL_WITHOUT=run.attached`. heph reads both once, before it loads any plugin. It does not start if it cannot use a value.

## Pinning a published build

`crates/bin-e2e/fixtures/plugins.lock` names published builds, one file per line: `r<N> <url> sha256=<hex>`. N is the newest number that the build speaks. Two tests of `crates/bin-e2e` use the builds, for each number in the file:

- `old_plugins` runs the pinned plugins in this tree's heph. They have to give what they give in the pinned heph, cache keys included.
- `old_hephs` runs a plugin that is built with this tree's SDK, the test cdylib, in the pinned heph.

Neither test needs the source of a pinned plugin, so a plugin can be in any repository. The SDK decides which numbers a plugin speaks, so a plugin's author has to test nothing of this.

**The pull request that adds number N + 1 pins number N.** `scripts/protocol-frozen.sh` fails without it. Nothing has to be done after a release.

1. Take the first release of heph that `master` published with number N, in `hephbuild/heph-artifacts-v1`, and wait until it says "complete". Never take a release that a pull request's build made.
2. Take at least one plugin whose newest number is N, from any repository's releases. If the plugin is not pinned yet, `crates/bin-e2e/tests/common/pins.rs` needs its options, a workspace and its targets.
3. Add a line for each file: heph for every platform, and for each plugin the manifest and the library for every platform. The hash is that of the file that you downloaded, and it must be the one that the manifest states.

Never change or remove a line. A pinned release must stay: don't delete it, and don't re-run the CI run that made it, because that would replace its files.

If heph gives an old plugin's target another key on purpose, `old_plugins` fails for that target. Say so in the pull request, and leave the key of that target out of the comparison.

## Cache keys

**Never in a key:** the protocol's number, a digest, the hello, which features are on, how old the plugin is. Rebuilding a plugin changes no key, unless its driver computes another `def_hash`. The host that a plugin runs on changes no key either. A guest's driver is responsible for its own `def_hash`, as every driver is.

**In the key:** what `protocol/marks.txt` calls `keyed`, such as `TargetDef.def_hash`, `Input.origin_id` and `Input.mode`. `crates/engine/src/engine/meta.rs` computes the key. `meta/tests/protocol_key.rs` changes each field in turn and fails where a mark is wrong. Its table `IN_NO_KEY` has the few fields that are marked `keyed` but change no key. They are marked `keyed` because they decide what is stored or served.

| Mark | Says |
|---|---|
| `identity`, on a message | it carries a target's identity, so each field is `keyed` or `not_keyed` |
| `no_key`, with a reason | heph folds nothing of the message itself into a key |
| `display_only` | it is only shown |
| `run_sees`, with a reason | no key holds the field, but a run can tell. The reason says who puts it in the key, usually the driver in `def_hash` |
| `run_unseen`, with a reason | no run can tell, so `drop` is fine |

**What stays with the driver.** heph puts none of these in a key, and a run can see each of them. A driver whose output depends on one hashes it into `def_hash`:

- that an unhashed input exists;
- what a `${runtime_read://…}` names;
- that there is an input whose target is transparent and has no members;
- the difference between a `staging` that is not set and `COPIED`.

[CACHE_KEYS.md](CACHE_KEYS.md#what-stays-with-the-driver) has the whole list.

A new `keyed` field takes `refuse`, because a heph that cannot compute the key has to refuse the target. The field goes into the key only where it is set, so that no other target's key changes. The shape of a `keyed` field never changes.
