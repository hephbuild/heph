# The `template` driver

The `template` driver renders a declared template file with declared variables
into a declared output. It uses no shell and no subprocess.

```python
target(
    name = "conf",
    driver = "template",
    src = glob("app.conf.j2"),
    out = "app.conf",
    vars = {"host": "0.0.0.0", "port": "8080", "tls": "on"},
)
```

## Why not `sed` or `envsubst`

People use `sed` and `envsubst` to fill in config files. Both put the
substitution in a shell. The result then depends on the host's `sed`, on
quoting, and on everything else in scope.

`heph tool coreutils` removes the first dependency, the host's `sed` (see
`COREUTILS.md`). This driver removes the shell completely. The template is an
input, the rendered file is an output, and the rendering happens in-process.

The renderer lives in `crates/template`. The `tmpl` applet (`COREUTILS.md`)
uses the same renderer. Do not copy it, although it is small. The two
properties below are *configuration*, and two copies of a configuration become
different over time. If only one copy enabled a loader, its templates could
read undeclared files, and nobody would notice.

## Two properties worth stating

**A template cannot read an undeclared file.** The minijinja environment has no
loader. `{% include %}` and `{% import %}` therefore fail and never read the
filesystem. A template that could read an undeclared file would break the
isolation of the target.

**The error for an undefined variable names the variable.** The environment
treats an undefined value as an error. In addition, the driver compares the
variables that a template references with `vars` *before* it renders.
minijinja's own message for a missing value is
`undefined value (in template:1)`, which does not say what is missing. The
driver's message does:

```
template //pkg:conf: template uses variables that `vars` does not supply:
prot, tls. Supplied: features, host, port
```

With this check, a typo gives an error that shows the fix. It never gives a
config file with a missing value.

The check compares only the *root* of a dotted path. minijinja reports
`{{ cfg.port }}` as the undeclared name `cfg.port`. If the check compared the
whole path, it would reject every template that reads a field or calls a method.
The check does not report names that a loop binds (`{% for item in items %}`).

## Values from another target

A `vars` value may be, or contain, a deferred value. `${read://pkg:name}` stands
for the contents of another target's single output (see `DEFERRED_VALUES.md`):

```python
target(
    name = "deploy",
    driver = "template",
    src = file("deploy.yaml.j2"),
    out = "deploy.yaml",
    vars = {"image": "${read://infra:registry}/app:${read://app:version}"},
)
```

At parse, the host turns each reference into a hashed edge. At run, it gives the
bytes to the driver, and the template sees a plain string. The def keeps the
reference as written, so `heph inspect def` and the def hash never build the
producer. The producer's content reaches the key through the edge.

The driver refuses `${src://…}` in `vars`. That reference names an artifact's
*path in a sandbox*. This driver renders in-process and has no sandbox to put an
artifact in. Use `${read://…}` for the contents.

## The cache key

`src` is a hashed input. An edit of the template therefore rebuilds the rendered
file and everything that depends on it. The driver does nothing special for this.

`vars` do not arrive through an input's hashout, so the driver adds them to the
def hash itself. It hashes the text of each value, unresolved. For a `${read:…}`,
the def hash holds only that a `read` stands there, not the address. The content
of the producer reaches the key through the edge, so renaming the producer changes
no key.

The driver holds `vars` in a `BTreeMap`. The config reaches the driver as a
`HashMap`, whose iteration order is random in each process. Without a fixed
order, the same target would have a different key on every run and would never
hit the cache.

`TEMPLATE_FORMAT_VERSION` is in the def hash too. The exec driver hashes its own
format version for the same reason. The rendered bytes depend on the renderer as
well as on the template, so a minijinja upgrade that changes the output must
change the key.

Increase `TEMPLATE_FORMAT_VERSION` when rendering changes. For example, version 2
marks a change to the trailing newline of a template: minijinja drops it by
default, and the renderer keeps it. The driver renders *files*, and a config file
without its final newline is wrong.

## Limits

`src` must produce exactly one file.

- **Several files** are an error that gives the count. There is no right choice
  between them: the first one would depend on the order of the walk.
- **No file** is an error that says to check that the address names a target
  with a file output.

`vars` values are strings. This is deliberate: it keeps the def hash stable, and
every value can be rendered. Structured values (lists, nested dicts) are the next
step if a real template needs them.
