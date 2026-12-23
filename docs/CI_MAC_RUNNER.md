# The self-hosted macOS runner

The darwin legs of `Build`, `Lint`, `Test` and `Binary E2E` can run on a Mac we
own, managed with [mac-runner](https://github.com/ditto-assistant/mac-runner). The `gate` job
in `.github/workflows/heph.yml` picks the runner from two repository variables:

| Variable | Holds | Used by |
|---|---|---|
| `SELF_HOSTED_MAC_RUNNER` | the Mac's custom label; unset means "don't use it" | pushes to `master`, and PRs from a branch of this repository |
| `MACOS_RUNNER` | a hosted runner's label | everything else, forks' PRs included |

`Perf` always uses a hosted runner: it needs a machine nobody else is using.

## Setting up a Mac

1. Install [Nix](https://nixos.org/download) (multi-user) and
   [mac-runner](https://github.com/ditto-assistant/mac-runner#installation).
   devenv is not needed: each job links the version `devenv.lock` pins.
2. Add the runner, **without container isolation** (container mode runs Linux).
   `user` isolation keeps jobs away from your files and credentials.

   ```bash
   mac-runner add --org hephbuild --isolation user --labels self-hosted-mac-runner
   ```

   An organization runner serves this repository only if its runner group
   allows public repositories. Limit that group to this repository.
3. Turn it on: `gh variable set SELF_HOSTED_MAC_RUNNER --body self-hosted-mac-runner`

A run has four such jobs, and a runner takes one at a time. Each runner needs
12–25 GB of disk for its checkout's `target/`, plus up to 10 GB for kache.

## When the Mac is away

GitHub queues a job for an offline runner; it does not move it to a hosted one.
Turn the variable off, then re-run what was queued:

```bash
gh variable delete SELF_HOSTED_MAC_RUNNER
gh run cancel <run-id>
gh run rerun <run-id>
```

## What a job does to the Mac

`.github/actions/setup-nix` checks `runner.environment` and, self-hosted, uses
the Nix that is there. It does not install Nix, touch the Nix profile, restore
or garbage-collect the Nix store, or save `~/.cargo` to the Actions cache. Each
runner has its own kache store, `~/Library/Caches/kache-ci-<runner name>`, so
CI's size limit and `kache daemon stop` reach neither yours nor another runner's.

mac-runner registers persistent runners (it never passes `--ephemeral`), and the
runner keeps `_work` between jobs. So each job empties its workspace first.

## Trust

The Mac outlives the job, so whatever runs there can leave something behind for
the next one, `master`'s release build included. The gate keeps forks' PRs off
it, approved or not, but a fork can edit the workflow in its own PR. That one
cannot start without your approval either, because of
**Settings → Actions → Approval for running fork pull request workflows**, set
to all external contributors. Keep it there, and read a PR's changes under
`.github/` before approving its run.
