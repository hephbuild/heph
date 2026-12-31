# Credentials: a target declares an identity, and heph obtains it.
#
# heph gives a target an empty environment. `pass_env` can pass a token in, but heph
# hashes that value into the target's definition. A session token then ends up in a
# cache key.
#
# A credential is a target instead. It declares three things: which identity is
# needed, an ordered list of ways to obtain it, and how to present it. The consumer
# only names the credential.
#
# One rule makes it safe: **a target's outputs must be identical whichever identity
# satisfied its credential requirement.** A credential grants *access*. It is not an
# *input*. Nothing about a credential reaches a cache key: not the material, not the
# chosen source, not the declaration, not even the names of the variables that it
# presents.
#
# Everything here runs without setup and without a real secret. The sources below
# produce fake material with `printf`. Try:
#
#   heph auth status
#   heph auth explain //credential:demo
#   heph run //credential:uses-it

# ── 1. the declaration ───────────────────────────────────────────────────────
#
# `sources` is an ordered chain. The *environment* picks the source, not the author.
# The rule to remember:
#
#   A probe answers "is this source applicable here?", not "will it succeed?".
#   The first applicable source IS the source. If heph cannot get the credential
#   from it, the chain fails and does not try the next source.
#
# Otherwise a misconfigured role in CI would silently be replaced by whatever
# ambient identity the runner has.
demo = target(
    name = "demo",
    driver = "auth.credential",
    sources = [
        # In CI: get an OIDC token from the runner. A laptop has no OIDC endpoint,
        # so heph skips this source there, and one declaration serves both. A
        # source can have its own `present`, because sources can give different
        # fields: this one gives `id_token`, the next one gives `token`.
        heph.auth.oidc(
            "gh.actions",
            audience = "example.heph.invalid",
            present = {"env": {"DEMO_TOKEN": "${id_token}"}},
        ),

        # Anywhere: a command that prints the credential on stdout. Use this form
        # for `vault read` or `aws configure export-credentials`. heph has no
        # source kind for each product, on purpose, because that list has no end.
        # A source is `exec` with a field map, or it is a target.
        heph.auth.exec(
            ["sh", "-c", 'printf \'{"token":"demo-not-a-real-secret","expires_in":600}\''],
            fields = {"token": "token"},
            expires = "expires_in",   # a number is seconds from now; an RFC 3339 string works too
        ),
    ],

    # How the material reaches a consumer. There are four keys and nothing else:
    # `env`, `files`, `helper` and `netrc`. A region, an account and a profile have
    # no key here, on purpose. They *select bytes*, so each is an ordinary hashed input
    # on the consumer.
    present = {"env": {"DEMO_TOKEN": "${token}"}},
)

# ── 2. the consumer ──────────────────────────────────────────────────────────
#
# The consumer needs only `credentials = [demo]`. It has no branch for CI, no wrapper
# script and no environment names. The same file works on a laptop and on a runner.
#
# `cache = True` (the default) is correct here, because the output does not depend on
# *who* ran the target. Some outputs contain the identity, such as a `terraform plan`
# that names the account, or a file with a presigned URL. A target with such an
# output is never cacheable, and says so with `cache = False`.
target(
    name = "uses-it",
    driver = "bash",
    credentials = [demo],
    out = "greeting.txt",
    # This command never prints the token. heph would remove it from the log (see
    # section 4), but a build step should not print a token at all.
    run = [
        'if [ -n "$DEMO_TOKEN" ]; then',
        '  echo "authenticated" > $OUT',
        'else',
        '  echo "no identity" > $OUT && exit 1',
        'fi',
    ],
)

# ── 3. a credential whose source is a target ─────────────────────────────────
#
# Use a target when the command that gets the credential needs tools, deps, an
# environment or more than one step. It then has everything that a target has: a
# runner, declared tools, the sandbox, the collection of outputs and the supervision
# of its process.
#
# This form has two rules:
#
# - It has no cheap probe, because heph cannot ask a target "are you applicable
#   here?" without running it. So `when` selects it, and not a probe.
# - It MUST be `cache = False`, and heph enforces that. Its outputs are secret
#   material. The outputs of a cacheable target go to the local cache, and from there
#   to the shared remote cache.
mint = target(
    name = "mint",
    driver = "bash",
    cache = False,                            # required of every credential source
    out = {"credential": "cred.json"},        # the reserved group, read as JSON
    # `$OUT_<GROUP>` is the path of a named output group, as in every other target.
    # A target that is a credential source has no variables of its own.
    run = 'printf \'{"token":"minted-not-a-real-secret","expires_in":300}\' > $OUT_CREDENTIAL',
)

derived = target(
    name = "derived",
    driver = "auth.credential",
    sources = [mint],
    present = {"env": {"DERIVED_TOKEN": "${token}"}},
)

target(
    name = "uses-derived",
    driver = "bash",
    credentials = [derived],
    cache = False,
    out = "ok.txt",
    run = 'test -n "$DERIVED_TOKEN" && echo ok > $OUT',
)

# ── 4. what heph does when a build step leaks one ────────────────────────────
#
# heph removes the values of a declared credential from the target's output before it
# writes `log.txt`. That log goes into the cache as an artifact and into the failure
# event, so removing the values at display time would be too late.
#
# Run this target and look at the output: the token is `[redacted]`.
#
# heph cannot catch every leak:
#
# - It does not remove material shorter than 8 bytes. Removing every "1" would damage
#   each number that a build prints.
# - A secret that the target transformed, for example with base64 or URL encoding,
#   stays in the log.
target(
    name = "leaks-it",
    driver = "bash",
    credentials = [demo],
    cache = False,
    out = "out.txt",
    run = [
        'echo "the token is $DEMO_TOKEN"',
        'echo done > $OUT',
    ],
)
