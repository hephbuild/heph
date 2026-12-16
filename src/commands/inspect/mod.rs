mod def;
pub(crate) mod deps;
mod deps_explorer;
pub mod failure;
pub mod file;
mod functions;
mod hashin;
mod hashout;
mod labels;
mod lint;
mod outputs;
mod packages;
mod path;
mod revdeps;
mod spec;
pub(crate) mod states;

use crate::tui::session::SessionSlot;
use clap::{Args, Subcommand};
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::tui::LogSink;

#[derive(Args)]
pub struct InspectArgs {
    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Option<InspectCommands>,
}

#[derive(Subcommand)]
pub enum InspectCommands {
    /// List packages matching a matcher
    ///
    /// Walks providers to discover packages and prints those matching the given
    /// matcher, one per line. With no argument, lists every package in the
    /// workspace.
    ///
    /// Examples:
    ///
    /// `heph inspect packages`
    ///
    /// `heph inspect packages //cmd/...`
    Packages(packages::Args),
    /// List the unique labels declared across matching targets
    ///
    /// Enumerates the targets in the packages matching the given matcher and
    /// prints the sorted, deduplicated set of their labels one per line. With
    /// no argument, scans the whole workspace.
    ///
    /// By default the labels are the ones providers list, read without
    /// resolving any target: fast, but a listed target that does not exist
    /// can contribute a label. `--exact` resolves every target and prints
    /// the exact set.
    ///
    /// Examples:
    ///
    /// `heph inspect labels`
    ///
    /// `heph inspect labels //cmd/...`
    ///
    /// `heph inspect labels --exact`
    Labels(labels::Args),
    /// Print a target's input hash
    ///
    /// Computes and prints the content hash of all the target's declared
    /// inputs — the key heph uses to decide a cache hit. Does not run the
    /// target.
    ///
    /// Example: `heph inspect hashin //cmd/server:bin`
    Hashin(hashin::Args),
    /// Print a target's output hashes
    ///
    /// Runs the target (or reads its cached result) and prints the content hash
    /// of each output artifact, one per line.
    ///
    /// Example: `heph inspect hashout //cmd/server:bin`
    Hashout(hashout::Args),
    /// Print the paths a target actually produces
    ///
    /// Runs the target (or reads its cached result) and prints every path in
    /// its output artifacts, one per line — the paths as a consumer sees them
    /// in its sandbox, after any filtering or relocation.
    ///
    /// This is the answer to "why did that file land there?" for a `group`
    /// target using `include`/`exclude`/`strip_prefix`/`prefix`/`rename`:
    /// compare the group's paths with its deps' to see exactly what the
    /// transform did.
    ///
    /// Examples:
    ///
    /// `heph inspect outputs //cmd/server:bin`
    ///
    /// `heph inspect outputs //cmd:dist --json` — one object, which also lists
    /// support files
    Outputs(outputs::Args),
    /// Print a target's spec, as supplied by its provider
    ///
    /// Prints the raw spec — the unresolved definition a provider returns
    /// before a driver parses it — as JSON by default (pretty on a terminal,
    /// one line when piped). The shape follows the engine and is not stable.
    ///
    /// Example: `heph inspect spec //cmd/server:bin`
    Spec(spec::Args),
    /// Print a target's resolved def (inputs, outputs, sandbox)
    ///
    /// Parses the target's spec into a def and prints it as JSON by default
    /// (pretty on a terminal, one line when piped), including declared
    /// inputs, outputs, and sandbox configuration. The shape follows the
    /// engine and is not stable. By default transitive deps are applied;
    /// pass --no-transitive for the direct def only.
    ///
    /// Examples:
    ///
    /// `heph inspect def //cmd/server:bin`
    ///
    /// `heph inspect def //cmd/server:bin --no-transitive`
    Def(def::Args),
    /// Print a target's input dependencies
    ///
    /// Resolves the target's def and prints the ref of each declared input,
    /// one per line. Pass -i/--interactive to browse the dependency tree in a
    /// TUI.
    ///
    /// Examples:
    ///
    /// `heph inspect deps //cmd/server:bin`
    ///
    /// `heph inspect deps //cmd/server:bin -i`
    Deps(deps::Args),
    /// Print the targets that depend on a target ("where is this used?")
    ///
    /// The reverse of `deps`: scans the workspace (or `--scope` packages) and
    /// prints every target that declares the given target as a direct input,
    /// one per line.
    ///
    /// Examples:
    ///
    /// `heph inspect revdeps //lib:core`
    ///
    /// `heph inspect revdeps //lib:core --scope //cmd/...`
    Revdeps(revdeps::Args),
    /// Print the chain of targets linking two targets
    ///
    /// Prints the shortest chain of hops linking A and B, one target per line.
    /// Argument order does not matter: both directions are searched, and the
    /// chain is printed from the dependent to the dependency. Hops follow each
    /// target's resolved deps, so a dep pulled in by another dep's transitives
    /// counts; pass --no-transitive to follow only the directly declared ones.
    /// When the two are unconnected, nothing is printed on stdout — the reason
    /// is logged instead.
    ///
    /// Examples:
    ///
    /// `heph inspect path //cmd/server:bin //lib:core`
    ///
    /// `heph inspect path //lib:core //cmd/server:bin` — same chain
    ///
    /// `heph inspect path //cmd/server:bin main.go`
    ///
    /// `heph inspect path //cmd/server:bin //lib:core --no-transitive`
    Path(path::Args),
    /// Print where a target's last failure was kept (log, failure_out, fixes)
    ///
    /// Reads the target's failure slot and prints its directory, then the
    /// path of each part the failed run left: `log` (the full process log),
    /// `out` (its `failure_out` matches, laid out as in the workspace) and
    /// `fixes` (every file an `in_place` write-back changed). Nothing is
    /// built: this reads what the last failure recorded, and a pass or cache
    /// hit since has cleared it.
    ///
    /// --json prints `{addr, slot, hashin, failed_at, log, out, fixes}`, the
    /// paths absolute and an absent part `null`, so a CI step or an agent can
    /// find a failed run's traces without knowing the slot's key. `hashin`
    /// (the failed run's input hash) and `failed_at` (milliseconds since the
    /// Unix epoch) are in the JSON only.
    ///
    /// With no recorded failure, the text form prints `no failure recorded
    /// for <addr>` on stderr and exits 1; --json prints `null` and exits 0,
    /// so a script tells "no failure" from "the command broke". A target
    /// that does not exist exits 1 with `error: no target …` and its
    /// suggestions, as every `inspect` does; --json prints `null` first.
    ///
    /// Examples:
    ///
    /// `heph inspect failure //web:e2e`
    ///
    /// `heph inspect failure //web:e2e --json`
    Failure(failure::Args),
    /// Explain a package's lint: config, enabled linters, suppressions
    ///
    /// Builds (or reads from the cache) the package's `lint-inspect` target
    /// and prints the explanation its plugin wrote: the lint config and its
    /// version, each enabled linter with where it was enabled (the config
    /// file and line, or the default set), and the findings that were
    /// suppressed, counted by reason with where each was suppressed. After a
    /// passing lint check this runs no lint again: it reads the reports that
    /// check cached.
    ///
    /// The argument is a package (`//pkg`, `./sub`), the current package when
    /// absent, or a target address (`//pkg:name`) to print another target's
    /// document. A failing lint check names this command in its message.
    ///
    /// --json prints the whole document as the plugin wrote it, versioned by
    /// its own `schema` field. A package with no `lint-inspect` target exits 1
    /// with `error: no target …`.
    ///
    /// Examples:
    ///
    /// `heph inspect lint //svc/api`
    ///
    /// `heph inspect lint --json`
    Lint(lint::Args),
    /// List the targets attached to a file, and the command each one runs
    ///
    /// A target's `attach` entries place it on files, lines or pattern
    /// matches (a test function, `main`); this prints each row for one file:
    /// where it sits, its doc's title, and the command a click on the
    /// editor's lens runs, quoted so it pastes into a shell. The editor's
    /// lenses come from the same resolver, so the two always agree.
    ///
    /// `PATH:LINE` keeps only the rows that line is in: every file row, and
    /// the symbol rows whose range holds it. Ranges are approximate: a range
    /// ends where the same entry matches next.
    ///
    /// A row for a cacheable target carries `--force`, so it re-runs instead
    /// of replaying a hit. A row for an entrypoint runs in your environment,
    /// uncached: its pass is not what CI runs (--explain names the target
    /// that is).
    ///
    /// --json prints `{file, line, rows, skipped, with_entries, explain}`:
    /// each row's `argv` is ready to exec and `cwd` is the workspace root.
    /// Nothing attached exits 0; a path outside the workspace, a directory or
    /// a missing file exits 1 (`null` under --json). docs/ATTACH.md has the
    /// whole model.
    ///
    /// Examples:
    ///
    /// `heph inspect file go/payments/charge_test.go`
    ///
    /// `heph inspect file go/payments/charge_test.go:14 --json`
    ///
    /// `heph inspect file cmd/server/main.go --explain`
    File(file::Args),
    /// Show the `provider_state(...)` declared across the package tree
    ///
    /// A `provider_state(provider="X", …)` call in a BUILD file configures
    /// provider `X` for that package and — depending on the provider — its
    /// descendants. This prints where those declarations live and what they
    /// carry: a `//pkg` header per package, then one line per state as
    /// `<provider>  <field>=<json> …`. Packages declaring nothing are omitted,
    /// so empty output means "no state here".
    ///
    /// Pass --inherited to see the whole chain a provider is handed for a
    /// package — its own declarations plus every ancestor's — each line
    /// prefixed with the package that declared it, root first. Which of two
    /// declarations wins is the provider's own policy; this only reports what
    /// applies.
    ///
    /// Examples:
    ///
    /// `heph inspect states` — every declaration in the workspace
    ///
    /// `heph inspect states //cmd/...`
    ///
    /// `heph inspect states //cmd/server --inherited` — what applies there
    ///
    /// `heph inspect states -p go --json`
    States(states::Args),
    /// List plugin-exposed functions (`heph.<plugin>.<fn>`)
    ///
    /// Prints every function registered by a plugin for use in BUILD files,
    /// in `heph.<plugin>.<function>` form, one per line.
    ///
    /// Example: `heph inspect functions`
    Functions(functions::Args),
}

impl InspectArgs {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        if let Some(cmd) = &self.command {
            return cmd.execute(sink, session, global);
        }

        Ok(())
    }
}

impl InspectCommands {
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match self {
            InspectCommands::Packages(args) => packages::execute(args, sink, session, global),
            InspectCommands::Labels(args) => labels::execute(args, sink, session, global),
            InspectCommands::Hashin(args) => hashin::execute(args, sink, session, global),
            InspectCommands::Hashout(args) => hashout::execute(args, sink, session, global),
            InspectCommands::Outputs(args) => outputs::execute(args, sink, session, global),
            InspectCommands::Spec(args) => spec::execute(args, sink, session, global),
            InspectCommands::Def(args) => def::execute(args, sink, session, global),
            InspectCommands::Deps(args) => deps::execute(args, sink, session, global),
            InspectCommands::Revdeps(args) => revdeps::execute(args, sink, session, global),
            InspectCommands::Path(args) => path::execute(args, sink, session, global),
            InspectCommands::Failure(args) => failure::execute(args, sink, session, global),
            InspectCommands::Lint(args) => lint::execute(args, sink, session, global),
            InspectCommands::File(args) => file::execute(args, sink, session, global),
            InspectCommands::States(args) => states::execute(args, sink, session, global),
            InspectCommands::Functions(args) => functions::execute(args, sink, session, global),
        }
    }
}
