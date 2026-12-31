# Credentials

Run it:

```bash
heph auth status                                # which identities apply here
heph auth explain //credential:demo             # and why the chain picked what it picked
heph run //credential:uses-it
heph run //credential:leaks-it --no-tui         # the token comes out as [redacted]
```

Nothing here needs setup or a real secret. The sources produce fake material with
`printf`.

## What to read for

**The consumer needs only one line.** `credentials = [demo]` is all that a consumer
writes. It has no branches for CI, no wrapper script and no environment names, and the
same file works on a laptop and on a runner. Everything that depends on the
environment is in the declaration above it, written once.

**The chain is ordered, and the environment picks the source.** Run
`heph auth explain //credential:demo` and read how heph goes through the chain. A
laptop has no OIDC endpoint, so heph skips the OIDC source and uses the `exec` source.
On a GitHub Actions runner, the same two sources resolve the other way.

The rule to remember is that a probe answers *"is this applicable here?"*, not
*"will it succeed?"*. The first applicable source **is** the source. If heph cannot
get the credential from it, the chain fails and does not try the next source.
Otherwise a misconfigured role in CI would silently be replaced by whatever ambient
identity the runner has.

**Nothing about a credential reaches the cache key.** Add `credentials = [demo]` to a
target, and its `heph inspect hashin` does not change. The reference, the declaration
and the names of the variables that it presents are all left out. The structure
guarantees that: the reference is an input with `hashed: false, runtime: false`, so
it cannot reach `hashin` at all. This is also what makes it possible to enforce the
contract:

> A target's outputs must be identical whichever identity satisfied its
> credential requirement.

**A presentation has no place for configuration.** It has three keys, `env`, `files`
and `helper`, and nothing else. A region, an account id, a project and a profile each
*select bytes*, so each is an ordinary hashed input on the consumer. Add
`"region": "eu-west-1"` to a `present` block, and heph tells you where it belongs.

**heph removes a leaked token before it reaches the disk.** `//credential:leaks-it`
echoes its own credential. heph removes the token from the output before it writes
`log.txt`. That log goes into the cache as an artifact and into the failure event, so
removing the token at display time would be too late.

## What is deliberately absent

- **No `heph.auth.vault()`, no `heph.auth.op()`, no `heph.auth.aws_sso()`.** That
  list has no end. Each entry would fix one workflow in a plugin, to save only four
  lines. A source is `exec` with a field map, or it is a target. The *presentation*
  presets exist for the opposite reason: those are third-party wire formats with
  exactly one correct encoding.
- **No command that prints material to a terminal.** The material would end up in the
  shell history, in a screen share or in a chat window. `heph run --shell` and
  `heph auth explain` already cover the two legitimate uses.
- **No `--no-credentials`.** Without an identity, a target gives a permission error,
  which is not an audit. The real audit is to run with two identities and get one
  output hash.

`docs/CREDENTIALS.md` has the full model, the helper presenters and the security
boundary. `docs/plugins/` has the sources and presenters of each vendor plugin.
