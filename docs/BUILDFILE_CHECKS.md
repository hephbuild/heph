# BUILD-file checks

Every package with a BUILD file gets three targets: `build-lint-check`,
`build-format-check` and `build-format`. They are always on. The code lives in
`crates/plugin-buildfile/src/pluginbuildfile/checks/`.

`heph run //...` rewrites BUILD files, and it fails on type errors and on
unformatted files. If you upgrade from a version without these checks, see
[What changes on upgrade](#what-changes-on-upgrade).

## What is not checked

`build-lint-check` runs Starlark's static typechecker and executes nothing. The
typechecker only checks the **body of each `def`**. It does not check top-level
statements, and most of a BUILD file is top level:

```python
def lib(name: str) -> None:
    n: int = name          # reported: type-error, inside a def

x: int = "s"               # not reported: top level
lib(1)                     # not reported: top level
```

heph still finds a bad top-level statement. Evaluation runs it with runtime type
checks, so `heph run`, `query` and `validate` fail on it. When
`build-lint-check` passes, every def body typechecks. It does not mean that the
whole file does.

For a `def` with no return type, the typechecker infers one from its `return`
statements, and checks calls to the `def` against that type. Lambdas cannot be
annotated, so they are exempt.

## The targets

| Target | Does | Writes | Labels |
|---|---|---|---|
| `//<pkg>:build-lint-check` | Static typecheck of the files the package owns. With `requireTypeAnnotations`, every `def` parameter (`*args`, `**kwargs` included) must have a type. You may leave out the return type, and the type of a parameter with a scalar literal default (not `None`, and not a list, dict or tuple display; see [Inferred types](#inferred-types)) | nothing | `build-lint-check`, `lint-check` |
| `//<pkg>:build-format-check` | Fails when an owned file differs from the formatter's output, the same rule as `heph tool build-fmt --check` | nothing | `build-format-check`, `format-check` |
| `//<pkg>:build-format` | Rewrites owned files to the formatter's output (`codegen = in_place`) | owned files | `build-format`, `format`, `fix` |

The Go plugin uses the same labels, so one label run covers both languages. heph
caches all three targets locally and never remotely, because a check costs
milliseconds per package. `//...` includes `build-format`, and so do
`label(fix)` and `label(format)`.

The lint key holds:

- the owned files;
- every file they load, transitively and by content;
- `requireTypeAnnotations`;
- heph's version;
- the names of the plugin functions;
- `driverKwargsDigest`;
- the BUILD `patterns`.

`driverKwargsDigest` covers the [`Kwargs`](#driver-kwargs) types of every
registered driver: each driver's name, keys and key types. A change to a driver's
schema that does not change those types, such as a doc edit, does not re-run
lint.

The format key holds the owned files, `indent` and heph's version.

Neither key affects an ordinary target. Turning the option on or off leaves
every other def hash unchanged.

Use `heph tool build-fmt` to format by hand or from an editor, and
`build-format` for the cached check. Both use the same format function.

## The option

```yaml
plugins:
  - builtin: buildfile
    options:
      requireTypeAnnotations: true   # default false
```

The typechecker always runs. The option controls only the annotation rule.

A profile does not merge plugin options key by key. A profile's
`builtin: buildfile` entry replaces the whole base entry. To keep
`requireTypeAnnotations` (and `patterns`, `indent`), the profile must repeat
them.

## Inferred types

heph's starlark infers two types that the rule would otherwise ask for. Their
annotations are therefore optional, and the typechecker still checks calls
against them:

- **The return type** of a top-level `def`: the union of what its `return`s
  give, plus `None` when the body can reach its end without a `return`.
- **A parameter with a literal default** takes the literal's type. `1` and
  `-1` give `int`. `1.5` and `-1.5` give `int | float`, the same type as
  `heph.types.Number`, so `f(2)` passes against `scale = 1.0`. `"s"` gives
  `str`, and `True` and `False` give `bool`.

`True` and `False` count only while the module does not rebind them anywhere.
An assignment, a `for`, a `load` or a `def` rebinds them, even one local to
another def. If the module rebinds them, annotate the parameter.

A list display (`[]`, `["a"]`), a dict display (`{}`) or a tuple display
(`()`), empty or not, gives a `list`, `dict` or `tuple` of `Any`. The
typechecker checks that callers pass the container, but never checks its
elements. A display does not say what goes in it. `requireTypeAnnotations`
therefore still asks for an annotation with no `Any` in it: write
`srcs: list[str] = []`. This limit holds only for a type that comes from a
default. An annotation that you write may contain `Any`.

These defaults infer nothing, so the parameter still needs an annotation:

- `None`, which means "optional something" (write `x: str | None = None`);
- a name (`x = DEFAULT`);
- a call;
- an operator (`1 + 1`, `not True`);
- `+` or `-` on anything but a number (`-True`, `--1`);
- `...`.

To accept more than the default's type, annotate the parameter. An annotation
always takes precedence over the default: `n: heph.types.Number = 1` takes a
float too, and `name: str | None = ""` takes `None`.

A wrapper parameter that forwards to a `target()` field (`deps`, `labels`,
`env`, `tools`, `pass_env`, `runtime_pass_env`) takes its `heph.types` alias:
`deps: heph.types.Deps = []`. With `requireTypeAnnotations` on, an
unannotated `deps = []` gets a finding that suggests the alias.

Only `build-lint-check` checks these types. Evaluation (`heph run`, `query`,
`validate`) checks only annotations. It accepts any argument for a parameter
whose type comes only from its default.

### Functions and `Any`

Starlark's `typing` namespace is in every BUILD file: `typing.Callable`,
`typing.Any`, `typing.Iterable` and `typing.Never`. A parameter that takes a
function names the function's parameter types and return type:

```python
def apply(fn: typing.Callable[[str], str], x: str) -> str:
    return fn(x)

def keep(xs: list[str], filter: list[str] | typing.Callable[[str], bool]) -> list[str]:
    ...
```

`build-lint-check` checks a function passed there against that signature:
`apply(_len, "s")`, with `def _len(s: str) -> int`, reports
``type-error: Expected type `typing.Callable[[str], str]` but got `def(s: str) -> int` ``.
Evaluation checks only that the argument is a function. `typing.Callable` alone
takes any function, and `typing.Any` takes any value. Both satisfy
`requireTypeAnnotations`, and heph checks neither any further.

### Allowing `None`

An annotated parameter takes `None` only when its annotation says `| None`, or
is a field alias, which includes `None`. The inferred type of a parameter never
includes `None`.

| Parameter | Takes `None` | Type checked by |
|---|---|---|
| `s: str` | no | lint and evaluation |
| `s: str \| None = None` | yes | lint and evaluation |
| `s = ""` | no | lint only |
| `s = None` | yes, and any other value | nothing; `requireTypeAnnotations` reports it |
| `deps: heph.types.Deps = None` | yes | lint and evaluation |
| `n: heph.types.Number \| None = None` | yes; `heph.types.Number` alone does not | lint and evaluation |

## Failure output

There is one line per finding, sorted by file, line and column. Each line
starts with a stable prefix. It ends with the fix, if there is one. A count line
follows:

```
pkg/BUILD:3:9: annotation: parameter `x` of `make_lib` has no type; add `: <type>`
pkg/BUILD:7:10: annotation: parameter `srcs` of `make_bin` is typed `list` by its default, a list of `Any`; add a type with no `Any`, e.g. `: list[str]`
pkg/defs.BUILD:12:5: type-error: Expected type `str` but got `int`
3 findings in //pkg
annotations are required by requireTypeAnnotations in .hephconfig (plugins: buildfile, options)
```

The last line appears only when there is an `annotation:` finding. When a
parameter is named like a `heph.types` alias (`deps`, `labels`, …), its finding
suggests that alias: `deps = []` ends with ``add `: heph.types.Deps` ``. For a
dict default the finding suggests `dict[str, str]`, and for a tuple default
`tuple[str, ...]`. Replace the element types with those the parameter really
takes.

The expected type in a `type-error:` may come from a parameter's default
rather than from an annotation. After `def f(n = 1)` on line 1, a call
`f("s")` at line 5 of another def reports:

```
pkg/BUILD:5:7: type-error: Expected type `int` but got `str`
```

To accept a `str` there too, annotate `n` (see
[Inferred types](#inferred-types)).

`build-format-check` prints `format: not formatted` lines and ends with
`run heph run //pkg:build-format to fix`.

A format finding names the first line that differs from the formatter's
output, and only that line. It deliberately shows no diff. The fix is to run
`build-format`, not to edit by hand, and one line is enough to find the place.

The text goes to the target's failure log (`heph inspect failure <addr>`). The
run's error is the count line. The line format is the contract. The checks
have no `--json` of their own. A program can run
`heph inspect failure --json <addr>`, which gives the path of the failure log.
The log holds these lines.

## CI

```
heph validate && heph run -e 'label(lint-check) || label(format-check)'
```

A `label()` alone in `-e` selects across the whole workspace, from any
directory. The positional form takes only one label on its own, so heph refuses
`heph run 'label(lint-check) || …' //...`. `heph validate` comes first because
it reports a shadowed check (see [Shadowing](#shadowing)). `run` does not report
one.

## Ownership: one owner per file

The package whose directory holds a file checks and formats it. A package that
only loads the file never does. The loading package discards the findings of a
loaded file, but still checks its own calls against the file's interface.

- **Name shared helpers `*.BUILD`.** The package owns a `defs.BUILD` next to its
  BUILD file like any BUILD file. Its def bodies are checked and it is
  formatted.
- **The gap.** Nothing checks a file that no package owns. Such a file is a
  non-BUILD file (`defs.star`) that only other packages load, or a loaded file in
  a directory with no BUILD file. It is still an input of every check that loads
  it, so editing it re-runs them. To find these files, heph would have to scan
  the whole workspace.
- **A package never owns a symlinked file**, even in its own directory.
  `build-format` neither reads nor rewrites it. A rewrite would change the
  link's target, which another package may own. Lint discards its findings, but
  still checks calls against its interface. Only the package that owns the link's
  target checks it, if there is one.

## Shadowing

There are no reserved names. A target declared with a check's name (in
`target()`, or by a plugin function) shadows the check. `list` emits the name
once, `get` returns the user's target, and `heph run //...` runs the user's
target and does not fail because of the conflict.

`heph validate` fails on every such conflict. It names the address, the place
where the target was declared and the check it shadows. It ends with the fix:
rename the target, or remove it to get the check back.

## Editor and CI differ

With `requireTypeAnnotations` on, the BUILD-file LSP marks each missing
annotation at its parameter, from the same checker. The editor does **not** show
type errors. Only `build-lint-check` reports them.

## Dev builds reuse stale verdicts

heph's version is in both keys. A dev build always reports `v0.0.0-dev`. After a
change to the checker or to the starlark fork, a local dev build can therefore
hit an old local result. That cache entry is local only, and builds stamped with
a version do not have this problem. Run with `--force` after you change the
checker.

## `heph.types`

`heph.types.X` names what `target()` accepts for one field. With it, a wrapper
`def` can type the parameters it passes through, and does not need `**kwargs`:

```python
def lib(name: str, deps: heph.types.Deps = None, labels: heph.types.Labels = None):
    target(name = name, driver = "bash", run = "true", labels = labels, transitive = {"deps": deps})
```

The field aliases are `Deps`, `Env`, `Labels`, `PassEnv`,
`RuntimePassEnv` and `Tools`. The contract is:

- A field alias means what `target()` accepts for that field at this heph
  version, **`None` included**, since every field is optional.
- A field alias widens with its field and never narrows. After a release contains
  a name, heph removes it only through a deprecation.
- Field aliases come only from `target()`'s own fields. A driver's
  [`Kwargs`](#driver-kwargs) types the driver's fields.
- `transitive` and `approval` have no alias. No Starlark type expresses a dict
  with fixed keys, so an alias would accept keys `target()` refuses.

One more alias does not come from a field. `heph.types.Number` is
`int | float`, the type a float default gives a parameter (see
[Inferred types](#inferred-types)). It does not include `None`, and no
annotation finding suggests it.

An unknown name such as `heph.types.Nope` fails before evaluation. The error
names the known aliases and the driver namespaces. `heph.types.Callable`,
`heph.types.Any` and the other names of starlark's `typing` also fail, and the
error points to `typing.<name>` (see [Functions and `Any`](#functions-and-any)).

The editor completes `heph.types.` with the aliases, then the driver namespaces.
On hover it shows what each alias stands for.

### Driver kwargs

`heph.types.<driver>.Kwargs` types a wrapper's `**kwargs` per key, for one
driver. `<driver>` is the name `target(driver = …)` takes, dots included
(`heph.types.bash.Kwargs`, `heph.types.oci.image.Kwargs`):

```python
def lib(name: str, **kwargs: heph.types.bash.Kwargs):
    target(name = name, driver = "bash", **kwargs)

def app():
    lib(name = "a", run = "echo")   # ok
    lib(name = "a", run = 1)        # type-error: `run` expects the field's type
    lib(name = "a", rnu = "echo")   # type-error: unknown key `rnu`
```

`heph.types.<driver>` exists for every driver the engine registers, and only
those. A builtin factory such as `bash` registers its driver only when
`.hephconfig` `plugins:` names it, so the example needs `bash` listed there.

The contract is:

- The keys are `target()`'s own fields except `driver`, plus the driver's
  fields. A driver field named like a `target()` field is `target()`'s.
- `Kwargs` is closed. A key it does not list is a type error.
- Every key is optional and accepts `None`. A wrapper supplies some fields
  itself, and `target()` reports a missing required field at evaluation.
- `driver` is not a key. The wrapper writes it, and the name of the type
  already fixes it.
- A field with fixed keys (`transitive`, `approval`) is
  `dict[str, typing.Any]`, because no Starlark type has fixed keys.
- A float field's key is `int | float`. It accepts an int, as the field does.
- A key is never narrower than its field. Lint may miss an error that evaluation
  finds, but never reports a value that evaluation accepts.
- Inside the def, `kwargs` is a dict of the keys' types, so passing it to
  `target()` typechecks.
- Lint checks every call, and so does evaluation.

Lint and evaluation report an error differently. Lint reports at the argument and
does not name the key:

```
pkg/BUILD:6:21: type-error: Expected type `None | str | list[str]` but got `int`
pkg/BUILD:7:21: type-error: Unexpected parameter named `rnu`
```

Evaluation fails the call and names the key:
``Unexpected key `rnu` for argument `kwargs`; known keys: …``, or
``Value `1` of type `int` for key `run` does not match the type annotation …``.

`heph.types.nope.Kwargs` fails before evaluation. The error names the drivers
that have one and points to `.hephconfig` `plugins:`, where drivers come from.
The error for `heph.types.bash.Nope` names the members that exist.

A driver whose name cannot be written as an attribute path gets no namespace. The
name is one with an empty segment, a segment named `Kwargs`, or a first segment
named like a field alias (`Deps`, …). Registry names are lowercase, so in
practice there is no such driver.

`Kwargs` follows the registered driver. It is not a fixed copy:

- If a driver is removed, renamed or left out of `plugins:`, every file that
  names its `Kwargs` fails before evaluation. That includes a file that only
  `load()`s a wrapper using it, even if nothing calls the wrapper.
- A call that passes a removed or narrowed driver field fails at evaluation, and
  the error names the key. Lint reports it at the argument.
- A new driver field widens the type.
- A new `target()` field changes the type of a driver key with the same name: the
  key becomes `target()`'s.

The editor completes `heph.types.<driver…>.` with `Kwargs` and the namespaces
under it. A hover on `Kwargs` lists its keys and their types. It marks each key
that the driver's schema requires with `(required by the driver)`. The mark is
only information: the key stays optional in the type.

## What changes on upgrade

- **`heph run //...` now rewrites BUILD files and can fail where it used to
  pass.** `//...` includes `build-format`, which rewrites every unformatted
  BUILD file in place. It also includes `build-format-check`, which fails on
  an unformatted file, and `build-lint-check`, which fails on a type error.
- Every workspace with the buildfile plugin gains three targets per package.
  A target already named `build-format`, `build-format-check` or
  `build-lint-check` keeps working and shadows the check. `heph validate`
  fails until it is renamed.
- `label(fix)` and `label(format)` now include `build-format` too.
- `label(lint-check)` and `label(format-check)` now fail on BUILD files with
  type errors or bad formatting that were never checked before.
- Lint now checks a call to an unannotated def against its inferred return
  type. This can report findings in code that used to pass.
- A parameter with a literal default now has that literal's type. After
  `def f(n = 1)`, `f(n = "s")` is a type error, and so is using `n` as a
  `str` inside `f`. Annotate the parameter to widen it. The most common new
  findings are:
  - `f(1.5)` against `n = 1`: write `n: heph.types.Number = 1`;
  - `f(None)` against `name = ""`: write `name: str | None = ""`;
  - a def that passes `deps = "//a:b"` to a wrapper declared with `deps = []`,
    which gives `deps` the type `list`: write `deps: heph.types.Deps = []`.
- With `requireTypeAnnotations` on, a parameter whose default is a list, dict
  or tuple display (`srcs = []`, `creds = {}`, `t = ()`) now needs an
  annotation. The annotation must have no `Any` in it. The default gives the
  parameter a type, but that is not enough. The finding names that type and
  suggests a fix.
- A plugin named `types` no longer loads. The name is reserved for
  `heph.types`, like `core`.
- `target(labels = None)` is now accepted and means that labels are left out. It
  used to be a type error. A wrapper can now pass
  `labels: heph.types.Labels = None` to `target()` unchanged.
