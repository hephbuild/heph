pub mod approval;
pub mod auth;
pub mod auth_helper;
pub mod bootstrap;
pub mod cli_typo;
pub mod completion;
mod copy_out;
pub mod errors;
pub mod gendocs;
mod global;
pub mod inspect;
pub mod json_contract;
pub mod log;
pub mod meta_json;
pub mod net_check;
pub mod progress_app;
pub mod query;
pub mod run;
pub mod run_json;
pub mod session;
pub mod terminal_tap;
pub mod tool;
mod utils;
pub mod validate;
pub mod version;

pub use global::{GlobalOptions, IgnoredBuildFlags};

use crate::tui::session::SessionSlot;
use clap::Subcommand;
use std::sync::Arc;

use crate::tui::LogSink;

#[derive(Subcommand)]
pub enum Commands {
    /// Build and run targets
    ///
    /// Resolves the matched target(s), builds their dependency graph, and runs
    /// them. Reuses cached results when inputs are unchanged. A single
    /// argument is a target address; two arguments are a label followed by a
    /// package matcher, selecting every target carrying that label. For richer
    /// selection use `-e '<expr>'` with the query language (described below).
    ///
    /// Examples:
    ///
    /// `heph run //cmd/server:bin` — run a single target
    ///
    /// `heph run test //...` — run every target labelled `test`
    ///
    /// `heph run //cmd/server:bin --shell` — open a shell in the target sandbox
    ///
    /// `heph run -e '//cmd/... && label(test)'` — run via a query expression
    ///
    /// `heph run -e '//... && !//vendor/...' --dangerously-allow-all` — run every target, excluding a subtree
    ///
    /// A `-e` selection that takes whole packages needs `--dangerously-allow-all`,
    /// which is dangerous and should be used very carefully: it runs every
    /// target the selection matches, which is probably not what was intended.
    #[command(visible_alias = "r")]
    Run(run::RunArgs),
    /// Inspect targets, packages, hashes, and deps
    ///
    /// Read-only introspection of the build graph. Subcommands print a target's
    /// spec, resolved def, input/output hashes, or dependencies, and list
    /// packages or plugin functions. Nothing is executed unless a provider
    /// must run a target to answer the query.
    ///
    /// Examples:
    ///
    /// `heph inspect packages //...`
    ///
    /// `heph inspect deps //cmd/server:bin`
    ///
    /// `heph inspect hashin //cmd/server:bin`
    #[command(arg_required_else_help = true, visible_alias = "i")]
    Inspect(inspect::InspectArgs),
    /// Query targets
    ///
    /// Prints the address of every target matched by the argument(s), one per
    /// line. Accepts the same address / label+matcher forms as `run`, plus
    /// `-e '<expr>'` for the query language (described below). Useful for scripting
    /// and for previewing what a selection matches before running it.
    ///
    /// Examples:
    ///
    /// `heph query //cmd/server:bin` — resolve a single address
    ///
    /// `heph query test //cmd/...` — every target labelled `test`
    ///
    /// `heph query -e '//...'` — every target in the workspace
    ///
    /// `heph query -e '//... && !//vendor/...'` — select with exclusion
    ///
    /// `heph query -e '//cmd/... && !label(slow)'` — select via a query
    #[command(visible_alias = "q")]
    Query(query::Args),
    /// Print a target's log
    ///
    /// The log bytes go to stdout, and one status line saying when the run was
    /// and where the log is from goes to stderr, so a pipe sees only the log.
    /// By default it shows the latest log heph holds for the address, from the
    /// run going on, the failure slot or the cache, without building anything.
    /// Exits 0 when it printed a log, whatever the target's outcome, and 1
    /// when there is none or the command failed.
    ///
    /// Examples:
    ///
    /// `heph log //cmd/server:bin` — the latest log
    ///
    /// `heph log -f //cmd/server:bin` — follow its run until it ends
    ///
    /// `heph log -n 20 //cmd/server:bin` — the last 20 lines
    ///
    /// `heph log --current //cmd/server:bin` — the log of the run matching its
    /// current inputs
    Log(log::Args),
    /// Validate all targets (link graph + check codegen outputs)
    #[command(visible_alias = "v")]
    Validate(validate::ValidateArgs),
    /// Prints version
    ///
    /// Prints the heph version string and exits.
    Version(version::Args),
    /// Sign in, and see which credentials are available here
    ///
    /// A credential is a target (`driver = "auth.credential"`) declaring what identity
    /// a build needs and how it may be obtained. These commands check them before
    /// a build: which apply in this environment, from which source, and until when.
    ///
    /// A build never signs anyone in. It fails with the exact command to run,
    /// and a person signs in with `heph auth login`.
    ///
    /// Examples:
    ///
    /// `heph auth status` — one row per declared credential
    ///
    /// `heph auth explain //auth:cloud` — why a chain picked what it picked
    ///
    /// `heph auth login` — run whichever sign-ins have gone stale
    Auth(auth::AuthArgs),
    /// Watch the heph runs going on in other terminals
    ///
    /// Every heph run records what it is doing under `~/.heph/sessions`.
    /// These commands list those sessions, print one, follow one live, and ask
    /// one for its in-flight report. They only read: nothing here cancels,
    /// signals or cleans up a session. Their own failures exit 1.
    ///
    /// Examples:
    ///
    /// `heph session list` — this workspace's sessions, live first
    ///
    /// `heph session show 02kf5` — what it is doing and what it is stuck on
    /// (an id's last 4–5 characters, or a live session's pid)
    ///
    /// `heph session attach 02kf5` — follow it; `q` detaches
    #[command(arg_required_else_help = true)]
    Session(session::SessionArgs),
    /// Developer tools
    ///
    /// Maintenance and housekeeping subcommands that operate on the workspace
    /// or the local cache rather than on individual targets.
    Tool(tool::ToolArgs),
    /// Generate markdown CLI reference
    #[command(name = "gen-docs", hide = true)]
    GenDocs(gendocs::GenDocsArgs),
}

impl Commands {
    /// The name of a command that builds nothing, with the build flags it was
    /// given and ignores ([`global::IgnoredBuildFlags`]). `None` for a command
    /// that uses them.
    pub fn ignored_build_flags(&self) -> Option<(&'static str, &[String])> {
        match self {
            Commands::Log(args) => Some(("log", args.build_flags.given())),
            Commands::Version(args) => Some(("version", args.build_flags.given())),
            _ => None,
        }
    }

    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match self {
            Commands::Run(args) => run::execute(args, sink, session, global),
            Commands::Inspect(args) => args.execute(sink, session, global),
            Commands::Query(args) => query::execute(args, sink, session, global),
            Commands::Log(args) => log::execute(args, session, global),
            Commands::Validate(args) => validate::execute(args, sink, session, global),
            Commands::Version(args) => version::execute(args),
            Commands::Auth(args) => args.execute(sink, session, global),
            Commands::Session(args) => args.execute(sink, session, global),
            Commands::Tool(args) => args.execute(sink, session, global),
            Commands::GenDocs(args) => gendocs::execute(args),
        }
    }
}
