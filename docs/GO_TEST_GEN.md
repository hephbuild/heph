# Go tests that write files: `test_gen`

Some Go tests can write the files they check, golden files for example. Declare
those files in `test.gen`, and the package gets a `test_gen` target. It runs the
package's tests with the same binary, test data and environment as `test`, plus
the variables you add, and writes the declared files back into the tree.

The plugin knows nothing about golden files. It only knows which files the tests
write and which variables to set.

This page assumes `heph run //pkg:test@v=<name>` already works for your package.

## Golden files

Your test helper reads an environment variable:

```go
// render/render_test.go
func golden(t *testing.T, name string, got []byte) {
	t.Helper()
	path := filepath.Join("testdata", name+".golden")
	if os.Getenv("UPDATE_GOLDEN") != "" {
		if err := os.WriteFile(path, got, 0o644); err != nil {
			t.Fatal(err)
		}
		return
	}
	want, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(got, want) {
		t.Errorf("%s: output differs from the golden file", path)
	}
}
```

Save this Starlark function as `tools/go/golden.star` in your repo. It declares
the test data and, when there are golden files, how to update them. Change the
names and the variable to fit your conventions: the plugin does not ship it.

```python
# tools/go/golden.star
def go_test_data(name, inputs = [], golden = [], env = {"UPDATE_GOLDEN": "1"}):
    if type(golden) == "dict":
        # One list per variant.
        files = [p for patterns in golden.values() for p in patterns]
        gen = {"env": env, "variants": {v: {"out": patterns} for v, patterns in golden.items()}}
    else:
        files = golden
        gen = {"env": env, "out": golden}
    target(
        name = name,
        driver = "group",
        deps = [glob(p) for p in inputs + files],
        labels = ["go_test_data"],
    )
    if golden:
        provider_state(provider = "go", test = {"gen": gen})
```

Call it in each package that has test data:

```python
# render/BUILD
load("//tools/go/golden.star", "go_test_data")

go_test_data(
    name = "testdata",
    inputs = ["testdata/*.json"],
    golden = ["testdata/*.golden"],
)
```

After you change the renderer:

```sh
heph run //render:test@v=host   # fails: output differs from the golden file
heph run //render:test_gen      # rewrites render/testdata/*.golden
git diff render/testdata        # review what changed
heph run //render:test@v=host   # passes
```

`host` is the name of a variant here. Use one of yours.

A new golden file needs no BUILD change: it matches the pattern, so `test_gen`
creates it, and its directory too if that is missing.

A package that uses another tool passes its own variable:

```python
go_test_data(
    name = "snapshots",
    golden = ["__snapshots__/*.snap"],
    env = {"UPDATE_SNAPS": "true"},
)
```

You can call the function several times in one package. The package still has one
`test_gen`, with every variable and every pattern.

## Without the function

Declare the files twice: as test data, and as what `test_gen` writes.

```python
target(
    name = "testdata",
    driver = "group",
    deps = [glob("testdata/*.json"), glob("testdata/*.golden")],
    labels = ["go_test_data"],
)

provider_state(
    provider = "go",
    test = {
        "gen": {
            "env": {"UPDATE_GOLDEN": "1"},
            "out": ["testdata/*.golden"],
        },
    },
)
```

| Key of `gen` | Meaning | Several declarations |
| --- | --- | --- |
| `out` | Patterns of the files the tests write, relative to the package | Joined |
| `env` | Variables for this run, laid over the ones `test` sets. Optional | Merged per variable: the deeper package wins, then the later call |
| `variants` | A map from variant name to an `out` and `env` of its own. Replaces `out` | Merged per variant, in the same way |

`env` is part of the cache key, and it wins over a variable of the same name that
`test` passes in from the host. `pre_run`, `runner`, `resources` and the rest
come from `test`.

A value in `env` may be a reference to another target's output, such as
`${read://tools:version}`. Use `read`, not `runtime_read`, for anything that
changes the files: a `runtime_read` value is not in the cache key, so a change
to it alone does not run the tests again.

`gen` does not change the cache key of `test` or `xtest`.

With `recursive = True`, `gen` applies to every tested package below as well. A
recursive `gen` that holds only `env` is a default: it creates no target, and the
packages that set `out` use it. So is an entry of `variants` without `out`, when
every `gen` that reaches the package is recursive.

## What it runs

A package with both `package render` and `package render_test` files has one
`test_gen`. It runs both test binaries, the second one even if the first fails,
and fails if either did.

- **The tests fail.** The target fails, and heph still writes the files back.
  One unrelated failing test does not discard the update. After a panic, a file
  can be half-written: check `git diff`. Uncommitted edits to that file are lost.
- **A test binary is killed**, by the out-of-memory killer for example (exit code
  128 or more). heph writes nothing back.
- **A declared file changes in the tree while the tests run.** heph writes
  nothing back and tells you to run it again.

Before the tests, `test_gen` runs `mkdir -p` for the directories your patterns
name before their first wildcard. It does so after `pre_run`, so `pre_run` cannot
count on them. `mkdir` must be on the target's `PATH`. heph's own
[coreutils](COREUTILS.md) provide it unless you turned them off.

A target named `test_gen` that you write in the BUILD file replaces the generated
one.

## Selecting it

`test_gen` has one label, `test-gen`.

| Command | Runs `test_gen` |
| --- | --- |
| `heph run test //...` | No |
| `heph run codegen //...` | No |
| `heph run test-gen //...` | Yes, and nothing else, unless you use the label yourself |
| `heph run -e 'codegen(in_place)' --dangerously-allow-all` | Yes, with every other target that updates files in place |

To check in CI that the files are current:

```sh
heph run //render:test_gen --frozen   # leaves the files alone, fails with a diff if one would change
```

`--frozen` shows its diff only when the tests pass. When they fail, you get the
test failure alone.

## Variants

If every variant writes the same files, use `out`. The one target,
`//render:test_gen`, runs the first variant by name that this machine can run.
`//render:test_gen@v=<name>` picks another.

If the files differ per variant, give each variant its own directory:

```python
# render/BUILD, per variant
load("//tools/go/golden.star", "go_test_data")

provider_state(
    provider = "go",
    variants = {
        "oss": {"goos": heph.core.os(), "goarch": heph.core.arch()},
        "enterprise": {"inherit": "oss", "tags": ["enterprise"]},
    },
)

go_test_data(
    name = "testdata",
    golden = {
        "oss": ["testdata/oss/*.golden"],
        "enterprise": ["testdata/enterprise/*.golden"],
    },
)
```

The function turns the dict into `gen.variants`. Each entry there can have an
`env` of its own, laid over the shared one.

Now there is one target per variant, and the bare `//render:test_gen` is an error
that lists them:

```sh
heph run //render:test_gen@v=oss          # writes testdata/oss/*.golden
heph run //render:test_gen@v=enterprise   # writes testdata/enterprise/*.golden
```

Your test picks the directory itself, for example from a constant in files with
`//go:build enterprise` and `//go:build !enterprise`.

A `go_test_data` target does not know about variants, so updating the files of
one variant makes the tests of the others run again.

A test binary runs only on its own platform. Asking for a variant of another
platform is an error that names the platform. `heph run test-gen //...` leaves
those variants out without a message.

## What is refused

A mistake in `gen` is an error of `test_gen`. It does not break `test`.

| `gen` value | Do this instead |
| --- | --- |
| An unknown key, such as `outs` | Use `env`, `out` or `variants` |
| Neither `out` nor `variants`, unless the `gen` is `recursive` | Set `out`, or `variants.<name>.out` if the files differ per variant |
| Both `out` and `variants` | Move `out` into the variants that write it |
| `../shared/*.golden`, or an absolute path | Declare it in the package that owns the files |
| `testdata/*.{golden,snap}` | List each pattern |
| `testdata/**` or `testdata/` | Write `testdata/**/*` |
| A pattern that matches `test_binary` or `xtest_binary`, such as `*` or `test*` | Name a directory or a file extension |
| A pattern for the package's own directory whose ending could be that of a `.go` file, such as `*.go`, `help*` or `*.[ch]`. The ending is the text after the last wildcard | Write to a directory, or write the extension out: `help*.txt` is fine, and so is `testdata/**/*.go` |
| A name that starts with `.heph` | Use another name: those files are heph's own |
| A variant that does not exist, or one without `out`, unless the `gen` is `recursive` | Fix the name, or set its `out` |
| Two variants that write to the same directory, or one inside the other. Case is ignored | Give each variant its own directory |
| A pattern that could write to a directory that the `gen` of a package below writes to | Use a narrower pattern in the package above |

The last check compares directories, not file names. A pattern with a wildcard
directory counts as reaching every directory below it. So with a package
`render/svg` that declares `*.json`, `**/*.golden` is refused in `render`, and
`testdata/**/*.golden` is fine.

The check sees only a package that declares `gen` itself. It does not see one
that gets its `gen` from a `recursive` declaration above it. **heph does not
refuse** a `recursive` declaration whose `out` reaches into packages below, such
as `**/*.golden`, but two targets then write the same files. Do not combine them.

heph follows a linked directory in the tree when it writes files back. Do not
declare an `out` under a directory that links outside the package.

## When something looks wrong

**"target not found: //render:test_gen".** Check, in this order:

1. `gen` reaches the package. `heph inspect states //render --inherited -p go`
   shows every declaration and the package it is in. One from a package above
   counts only with `recursive = True`, and one that holds only `env` creates no
   target.
2. Its tests are not turned off with `test = False`.
3. It has `_test.go` files that the variant builds.
4. The Go plugin is new enough: see [Versions](#versions).

**`test_gen` fails as `test` does, or passes and changes nothing.** You probably
forgot `env`, or its name is not the one your helper reads. `out` without `env`
is allowed, because some tests always write their files. `heph inspect spec
//render:test_gen` shows a description in `doc` that says what the target writes
and which variables it sets:

```text
writes testdata/*.golden; gen.env: none
```

**`test_gen` passes, but a new file is not in the tree.** It does not match
`gen.out`. heph writes back only what you declared. A file outside the patterns
is lost without a message.

**`test` says "no such file" for a file that is in the tree.** No `go_test_data`
target holds it. `gen.out` alone does not make a file test data.

**`test_gen` does not say which files it wrote.** When it passes, it looks the
same whether it wrote ten files or none: use `git diff`. When the tests fail,
heph lists the files it still wrote.

**The next `test_gen` runs the tests again.** That is expected once after an
update, because the changed files are inputs of the package. The run after that
is a cache hit. If it never settles, a test writes something that changes on each
run, such as a timestamp or a random ID.

**"output collision".** Two targets provide the same file. This happens when a
`relocate` target, or any other target, builds test data at a path that matches
`gen.out` and is in the tree too. Keep built test data out of `gen.out`. If the
file is not in the tree yet, heph refuses to write it there and names the target
that built it.

**A file stays after you removed its test.** `test_gen` never deletes a file, and
does not report the ones no test writes any more. Delete them yourself.

## Versions

You need heph and the Go plugin from the release that contains this change, or
later.

- An older Go plugin does not know `gen`, and fails `test` with an unknown key
  error.
- An older heph may not have the `relocate` driver, which a package with both
  kinds of test files needs. It also does not refuse to write a file that another
  target built into the tree. A result it cached is written back without that
  check, by a newer heph too.
