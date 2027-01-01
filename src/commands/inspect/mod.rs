mod def;
pub(crate) mod deps;
mod deps_explorer;
pub mod failure;
pub mod file;
pub mod functions;
mod hashin;
mod hashout;
mod labels;
pub(crate) mod network;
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
    /// inputs. This is the key that decides a cache hit. Does not run the
    /// target.
    ///
    /// To see why a key moved, `diff` the output of `--inputs` from both
    /// sides. If only `def_hash` differs, `diff` that of
    /// `heph inspect def //cmd/server:bin`.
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
    /// its output artifacts, one per line. These are the paths as a consumer
    /// sees them in its sandbox, after any filtering or relocation.
    ///
    /// This is the answer to "why did that file land there?" for a `relocate`
    /// target: compare its paths with its dep's to see exactly what
    /// `include`/`exclude`/`strip_prefix`/`prefix`/`rename` did.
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
    /// Prints the raw spec: the unresolved definition a provider returns,
    /// before a driver parses it. It is JSON by default (pretty on a terminal,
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
    /// When the two are unconnected, nothing is printed on stdout, and the
    /// reason is logged instead.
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
    /// --json prints one object that holds, among other fields, `addr`,
    /// `slot`, `hashin`, `failed_at`, `log`, `out` and `fixes`. Its paths are
    /// absolute and an absent part is `null`, so a CI step or an agent can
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
    /// uncached: its pass is not a CI pass. --explain names the cached targets
    /// attached to the same file, which CI may run instead.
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
    /// Check if a target accepts a server's certificate, and show the added CAs
    ///
    /// Use `--check <host>` when the log of a target has a certificate error,
    /// such as `certificate signed by unknown authority`, `unable to get local
    /// issuer certificate` or `CERTIFICATE_VERIFY_FAILED`. Take the host from
    /// the message. heph connects to it as the target would, and says whether
    /// the target accepts its certificate, who signed it, and what to do next.
    ///
    /// The check sends no request, and the command of the target does not run.
    /// The port is 443 unless you give one. Without a target, heph connects as
    /// a target without a runner would. The driver of a target decides how the
    /// check connects, and some drivers refuse. Variables whose value needs a
    /// build or a sign-in are not tested, and the report lists them.
    ///
    /// If the target accepts the certificate but its tool still fails, the tool
    /// probably does not read `SSL_CERT_FILE`. Add the variable that it reads
    /// to `caVariables`, an option of the `exec` plugin in `.hephconfig`.
    ///
    /// With or without `--check`, the report lists the CAs added to this
    /// machine, where each one comes from, and the file that targets get with
    /// them. Some networks intercept TLS with such a CA. The report also shows
    /// the proxy variables of heph's own environment, without user name or
    /// password. heph gives targets no proxy variable.
    ///
    /// With a target, the report is for runs in the runner of that target, or
    /// on this machine without one. The target can also be a runner. This can
    /// build the runner, but never the target.
    ///
    /// The report does not promise that the target uses the file. Its driver
    /// decides that, and which variables name the file. The target or a
    /// credential can also set the same variables. To see the variables of a
    /// target, run `env` in it.
    ///
    /// Set `HEPH_ADDED_CAS` to `on` or `off` in the environment of heph to
    /// change what targets get. docs/EXEC_RUNNERS.md has the details, under
    /// "Certificate errors".
    ///
    /// Examples:
    ///
    /// `heph inspect network //web:e2e --check example.com`
    ///
    /// `heph inspect network --check example.com:8443`
    ///
    /// `heph inspect network //web:e2e --json`
    Network(network::Args),
    /// Show the `provider_state(...)` declared across the package tree
    ///
    /// A `provider_state(provider="X", …)` call in a BUILD file configures
    /// provider `X` for that package and, depending on the provider, its
    /// descendants. This prints where those declarations are and what they
    /// hold: a `//pkg` header per package, then one line per state as
    /// `<provider>  <field>=<json> …`. Packages declaring nothing are omitted,
    /// so empty output means "no state here".
    ///
    /// Pass --inherited to see the whole chain a provider gets for a package:
    /// its own declarations plus every ancestor's, root first. Each line
    /// starts with the package that declared it. Which of two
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
    /// in `heph.<plugin>.<function>` form, one per line. `--json` adds the
    /// plugin's version, the host that runs the function and where a
    /// Starlark function is defined (`@<plugin>/<relpath>:<line>`).
    ///
    /// Example: `heph inspect functions --json`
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
            InspectCommands::File(args) => file::execute(args, sink, session, global),
            InspectCommands::Network(args) => network::execute(args, sink, session, global),
            InspectCommands::States(args) => states::execute(args, sink, session, global),
            InspectCommands::Functions(args) => functions::execute(args, sink, session, global),
        }
    }
}
