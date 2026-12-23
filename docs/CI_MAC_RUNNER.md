# The self-hosted macOS runner

The darwin legs of `Build`, `Lint`, `Test` and `Binary E2E` run on GitHub's
runners, and overflow to a Mac we own when GitHub has no room for them.
`.github/workflows/pick-mac-runner.sh` decides, just before the jobs queue.

A job goes to our Mac only when all of these hold:

- GitHub has no room: this repository already has 5 hosted macOS jobs running or
  queued (the free plan's limit), or one of them has been queued for over two
  minutes, which means GitHub itself is out of Macs;
- one of our runners is online and idle;
- the run is a push, or a PR from a branch of this repository. A fork's PR never
  goes there.

Any doubt, such as a failed API call, means GitHub's runner. `Perf` always uses
GitHub's: it needs a machine nobody else is using.

| Setting | Holds |
|---|---|
| `MACOS_RUNNER` (variable) | the hosted runner's label |
| `SELF_HOSTED_MAC_RUNNER` (variable) | our Mac's custom label; unset turns the overflow off |
| `RUNNER_TOKEN` (secret) | a token that can list the organization's runners; unset turns the overflow off |

## What it cannot do

GitHub never moves a queued job to another runner, so the choice is final:

- A job already waiting for a GitHub runner keeps waiting, even if our Mac is
  idle. When GitHub runs out, the first jobs to hit that wait; the ones after
  them overflow. To move a waiting run, cancel it and re-run **all** its jobs:
  re-running only the failed ones reuses the old choice.
- A job sent to our Mac waits for it, up to a day, if the Mac goes offline first.
- The limit is the organization's, but only this repository's jobs are counted.
- Two runs that choose at the same moment can both count the same free slot.

## Setting up a Mac

1. Install [Nix](https://nixos.org/download) (multi-user) and a runner manager,
   for example [mac-runner](https://github.com/ditto-assistant/mac-runner#installation).
   devenv is not needed: each job links the version `devenv.lock` pins.
2. Add the runner, **without container isolation** (container mode runs Linux).
   `user` isolation keeps jobs away from your files and credentials.

   ```bash
   mac-runner add --org hephbuild --isolation user --labels self-hosted-mac-runner
   ```

3. In the organization's **Settings → Actions → Runner groups**, let the
   runner's group accept public repositories, limited to this one. Do this
   before the next step: GitHub lists the runner as online either way, so jobs
   would be sent to it and never start.
4. Create a fine-grained token for the organization with the organization
   permission **Self-hosted runners: Read-only**, then:

   ```bash
   gh secret set RUNNER_TOKEN
   gh variable set SELF_HOSTED_MAC_RUNNER --body self-hosted-mac-runner
   ```

A runner takes one job at a time. Each needs 12–25 GB of disk for its checkout's
`target/`, plus up to 10 GB for kache.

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
the next one, `master`'s release build included. Forks' PRs are kept off it,
approved or not, but a fork can edit the workflow in its own PR. That one cannot
start without your approval either, because of
**Settings → Actions → Approval for running fork pull request workflows**, set
to all external contributors. Keep it there, and read a PR's changes under
`.github/` before approving its run.
