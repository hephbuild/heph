# Contributing to heph

Contributions are welcome, from individuals and from companies.

1. For anything larger than a small fix, open an issue first so we can agree on
   the approach.
2. Set up the [development environment](#development-environment).
3. Make the change, with a test, and run `lint` in the devenv shell.
4. Open a pull request against `master` on
   [hephbuild/heph](https://github.com/hephbuild/heph) and accept the
   [Contributor License Agreement](CLA.md) by checking its box.

All contributions are made in public, through pull requests on GitHub. Patches
sent privately are not accepted.

## Using AI

AI-assisted contributions are welcome. AI slop isn't. heph is itself built with a
lot of AI help, so the question is never which tool you used, but whether you
stand behind the result.

Slop is output that nobody checked before asking someone else to: code its author
can't explain, a fix for a bug nobody reproduced, or a wall of text around one
sentence of substance. It takes a minute to generate and an hour to review. A
contribution should be worth more to heph than the time it takes to review.

If you use AI:

- **Own it.** Read, understand and test every line before you open the pull
  request. You are its author, and you should be able to explain any part of it
  without asking the AI.
- **Say so.** Name the tool in the pull request, and what you used it for.
  Autocomplete, spelling fixes and translation don't need a mention.
- **Verify what it finds.** Reproduce a bug or security issue yourself before
  reporting it, and include the steps.
- **Speak for yourself.** Write descriptions and replies in your own words, and
  keep them short. Don't paste a reviewer's question into a chatbot and its answer
  back. Translating your own words is fine.
- **Stay in the loop.** Don't let an agent open issues, pull requests or comments
  without you reviewing each one first.

Pull requests and issues that ignore this may be closed without a detailed review,
and repeat offenders may be blocked. If you're learning, you're welcome here: start
small and ask questions.

These rules are for outside contributors. heph's maintainers are exempt and use AI
at their own discretion.

They draw on the policies of [LLVM](https://llvm.org/docs/AIToolPolicy.html),
[Ghostty](https://github.com/ghostty-org/ghostty/blob/main/AI_POLICY.md),
[the Linux kernel](https://docs.kernel.org/process/generated-content.html),
[curl](https://curl.se/dev/contribute.html) and
[Astral](https://github.com/astral-sh/.github/blob/main/AI_POLICY.md).

## Development environment

[Install devenv](https://devenv.sh/getting-started/), then:

```sh
devenv shell              # the Rust toolchain and every other tool
gen                       # generate the protobuf bindings and the plugin protocol's code; rerun after a .proto change
cargo build
cargo test -p <crate>     # the tests of the crate you changed
lint                      # clippy and format checks, as CI runs them
```

CI runs the full test suite on every push.

### RustRover

Run `devenv build`, then point RustRover at:

- the toolchain: `echo "$(pwd)/.devenv/profile/bin"`
- the standard library: `devenv shell 'echo $RUST_SRC_PATH'`

## Licensing of contributions

heph is published under the [PolyForm Shield License 1.0.0](LICENSE.md), and
commercial licenses are available separately. The [CLA](CLA.md) lets the maintainer
include your work in both, and change heph's license later, without asking each
contributor. You keep the copyright in what you contribute.

By opening a pull request you accept the CLA for everything in it. The "CLA" check
records that, and a pull request isn't merged until it passes. Everyone with a commit
in the pull request must accept:

- the author ticks the box in the pull request's description;
- anyone else comments `I have read and accept the heph CLA 1.0`.

heph's maintainers don't need to do either. If you contribute as part of your job,
check that your employer allows it.
