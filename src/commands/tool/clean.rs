use crate::tui::session::SessionSlot;
use std::io::Write;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use clap_complete::engine::ArgValueCompleter;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::run::QUERY_LANG_HELP;
use crate::commands::utils::resolve_matcher;
use crate::engine::{CleanStats, Engine, get_cwp};
use crate::htmatcher::Matcher;
use crate::htpkg::PkgBuf;
use crate::htquery;
use crate::tui::{self, App, AppContext, LogSink, human_bytes};

#[derive(clap::Args, Clone)]
#[command(
    arg_required_else_help = true,
    override_usage = "heph tool clean <TARGET_ADDRESS>\n       heph tool clean <LABEL> <PACKAGE_MATCHER>\n       heph tool clean -e <EXPR>",
    after_long_help = QUERY_LANG_HELP
)]
pub struct CleanArgs {
    /// Target address (e.g., //pkg:name) OR Label
    #[arg(value_name = "TARGET_ADDRESS/LABEL", add = ArgValueCompleter::new(complete_target_addr))]
    pub arg1: Option<String>,
    /// Package matcher (only if first argument is a Label)
    #[arg(value_name = "PACKAGE_MATCHER")]
    pub arg2: Option<String>,
    /// Select targets with a query expression, e.g. -e '//pkg/... && !//vendor/...'
    ///
    /// &&, ||, !, parentheses, label(), driver(), tree_output(), codegen(); not with a positional target. The language is below.
    #[arg(
        short = 'e',
        long = "expr",
        value_name = "EXPR",
        conflicts_with = "arg1"
    )]
    pub expr: Option<String>,
    /// Also delete persistent scratch caches: with an ADDRESS that declaration's, alone every one in the workspace
    ///
    /// The same operation as `heph tool scratch rm`; see docs/SCRATCH.md.
    #[arg(long)]
    pub scratch: bool,
    #[command(flatten)]
    pub out: output::JsonArgs<CleanView>,
}

/// `heph tool clean --json`: what the clean removed.
#[derive(Debug, Default, serde::Serialize, output::Record)]
pub struct CleanView {
    /// Targets that lost at least one revision; 0 when nothing matched.
    targets_cleaned: usize,
    /// Cache revisions deleted.
    revisions_removed: usize,
    /// Bytes freed by the deleted revisions.
    bytes_removed: u64,
    /// Selected targets not fully deleted; each is logged, and any fails the command.
    errored: usize,
    /// Run-log directories of hephs that ended without removing them.
    run_log_dirs_removed: usize,
    /// Scratch caches deleted; `null` without `--scratch`.
    scratch_caches_removed: Option<usize>,
    /// Bytes those scratch caches held; `null` without `--scratch`.
    scratch_bytes_removed: Option<u64>,
}

impl CleanView {
    fn new(stats: &CleanStats, scratch: Option<(usize, u64)>) -> Self {
        Self {
            targets_cleaned: stats.targets_cleaned,
            revisions_removed: stats.revisions_removed,
            bytes_removed: stats.bytes_removed,
            errored: stats.errored,
            run_log_dirs_removed: stats.run_log_dirs_removed,
            scratch_caches_removed: scratch.map(|(n, _)| n),
            scratch_bytes_removed: scratch.map(|(_, bytes)| bytes),
        }
    }
}

/// Resolve the selection as `run` and `query` do, with **no default**.
///
/// A bare `heph tool clean` deliberately does not mean `//...`. This command
/// deletes, so a stray Enter must not cost every warm entry on the machine.
/// Clearing everything is one explicit command: `heph tool clean all //...`.
/// `arg_required_else_help` catches the bare invocation before it reaches here.
/// This function covers the rest (e.g. flags but no selection), where clap sees
/// arguments and does not print the help.
///
/// `dangerously_allow_all` is on, as it is for `query` and not for `run`.
/// `all //some/dir` names a package without naming a label, and with that form
/// `clean` never resolves the graph. `run` must resolve whatever it selects, so
/// it gains nothing from the shorthand.
fn selection(args: &CleanArgs, cwp: &PkgBuf) -> anyhow::Result<Matcher> {
    resolve_matcher(&args.expr, &args.arg1, &args.arg2, cwp, true)
}

struct CleanApp {
    engine: Arc<Engine>,
    matcher: Matcher,
    fail_fast: bool,
    out: output::JsonArgs<CleanView>,
    /// What `--scratch` with an address removed, before the clean ran.
    scratch: Option<(usize, u64)>,
}

impl CleanApp {
    /// Label for both views. Names what is being cleaned, so the TUI header and
    /// the CI summary line say which selection the counts belong to.
    fn label(&self) -> String {
        format!("Cleaning {}", htquery::format(&self.matcher))
    }
}

#[async_trait]
impl App for CleanApp {
    type Output = ();
    type TuiView = tui::TuiProgressView;
    type CiView = tui::GcCiView;

    fn tui_view(&self) -> Self::TuiView {
        tui::TuiProgressView::with_header(Box::new(tui::GcHeader::new(self.label())))
    }

    fn ci_view(&self) -> Self::CiView {
        tui::GcCiView::new(self.label())
    }

    async fn run(self, ctx: AppContext) -> anyhow::Result<()> {
        let rs = self
            .engine
            .new_state_with_events(self.fail_fast, ctx.event_sender());
        let selection = htquery::format(&self.matcher);
        // A partial clean is a clean of what matched, and says so. This sink
        // holds what the walk skipped, because the private request that `clean`
        // resolves on is gone by the time the command ends.
        let gaps = crate::engine::Gaps::new(selection.clone());
        let res = self
            .engine
            .clone()
            .clean(
                rs.clone(),
                &self.matcher,
                crate::engine::Discovery::keep_going_unless(self.fail_fast, &gaps),
            )
            .await;

        let (out, scratch) = (self.out, self.scratch);
        let cancelled = || rs.ctoken().is_cancelled();
        crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |stats| {
            if out.enabled() {
                out.record(&CleanView::new(&stats, scratch), &cancelled)?;
            } else {
                print_summary(&mut std::io::stdout().lock(), &stats, &selection)
                    .context("writing the clean summary")?;
            }
            all_cleaned(&stats)
        })
        .await
    }
}

/// The one line the command exists to print.
///
/// A selection that matched no cached target is **not** an error: `clean` is
/// idempotent, and "nothing cached for this selection" already holds. But it is
/// the outcome most likely to be a typo, so the line says it explicitly. A
/// success with zero counts would read the same as having freed nothing.
fn print_summary(out: &mut impl Write, stats: &CleanStats, selection: &str) -> std::io::Result<()> {
    if stats.targets_cleaned == 0 && stats.errored == 0 {
        return writeln!(out, "Nothing to clean: no cached entries match {selection}");
    }
    writeln!(
        out,
        "Cleaned {} target(s) · {} revision(s) · {} freed",
        stats.targets_cleaned,
        stats.revisions_removed,
        human_bytes(stats.bytes_removed),
    )
}

/// The command's own failure, once it has said what it did delete: something
/// it was asked to delete is still there.
fn all_cleaned(stats: &CleanStats) -> anyhow::Result<()> {
    anyhow::ensure!(
        stats.errored == 0,
        "{} target(s) could not be fully cleaned; see the logs above",
        stats.errored
    );
    Ok(())
}

/// The line `--scratch` prints for what it removed.
fn print_scratch(removed: (usize, u64)) -> anyhow::Result<()> {
    let (n, freed) = removed;
    writeln!(
        std::io::stdout(),
        "Removed {n} scratch cache(s), freed {freed} bytes."
    )
    .context("writing the scratch summary")
}

pub fn execute(
    args: &CleanArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: CleanArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let cwp = get_cwp()?;

    // `--scratch` alone means "clear the scratch store", with no target
    // selection to make. So it must not go through `selection`, which refuses
    // an empty one instead of wiping the target cache.
    if args.scratch && args.arg1.is_none() && args.expr.is_none() {
        let (engine, _shutdown) = bootstrap::new_engine(&global, session)?;
        let removed = engine.scratch_remove(None)?;
        if args.out.enabled() {
            // No target selection was made, so no target was cleaned.
            let view = CleanView::new(&CleanStats::default(), Some(removed));
            return args.out.record(&view, &output::never_cancelled);
        }
        return print_scratch(removed);
    }

    let matcher = selection(&args, &cwp)?;
    let (engine, shutdown) = bootstrap::new_engine(&global, session)?;
    let mut scratch = None;
    if args.scratch
        && let Some(addr) = args.arg1.as_deref()
    {
        let removed = engine.scratch_remove(Some(addr))?;
        if !args.out.enabled() {
            print_scratch(removed)?;
        }
        scratch = Some(removed);
    }
    // Under the output flags stdout carries the record alone.
    let interactive = tui::should_use_tui(global.no_tui) && !args.out.enabled();
    let app = CleanApp {
        engine,
        matcher,
        fail_fast: global.fail_fast,
        out: args.out,
        scratch,
    };
    tui::run_app(app, sink, session, interactive, shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Subcommand as _;

    /// Global options and a subcommand's own args live in one clap command. Two
    /// flags that share an *id* there cause a runtime panic on access. It is not
    /// a build error, and `--help` does not show it.
    ///
    /// `clean` has `--scratch` (a bool). A global flag with the id `scratch`
    /// and another type makes every `heph tool clean` panic with "Mismatch
    /// between definition and access of `scratch`".
    ///
    /// So this test parses the globals *and* a subcommand together, and reads
    /// both values. A harness with the globals alone cannot catch the clash.
    #[test]
    fn clean_and_the_globals_do_not_share_an_argument_id() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct TestCli {
            #[command(flatten)]
            global: crate::commands::global::GlobalOptions,
            #[command(subcommand)]
            cmd: TestCmd,
        }

        #[derive(clap::Subcommand)]
        enum TestCmd {
            Clean(CleanArgs),
        }

        let cli = TestCli::try_parse_from(["heph", "clean", "--scratch", "--no-scratch"])
            .expect("both flags must parse together");
        // Only reading both values panics on a shared id; parsing does not.
        assert!(cli.global.no_scratch, "the global flag must be readable");
        let TestCmd::Clean(clean) = cli.cmd;
        assert!(clean.scratch, "clean's own flag must be readable");
    }

    /// The positional/expr forms, as clap would fill them. The `<LABEL>
    /// <PACKAGE_MATCHER>` pair is deliberately absent: `matcher_from_args`
    /// resolves that one against the *process* cwd via `engine::get_cwp()`, so it
    /// needs a real workspace and is covered by the e2e suite instead.
    fn args(arg1: Option<&str>, expr: Option<&str>) -> CleanArgs {
        CleanArgs {
            arg1: arg1.map(str::to_string),
            arg2: None,
            expr: expr.map(str::to_string),
            scratch: false,
            out: output::JsonArgs::default(),
        }
    }

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        let view = CleanView::new(&CleanStats::default(), Some((1, 10)));
        assert_eq!(view.scratch_caches_removed, Some(1));
        output::check_keys(&view)
    }

    #[test]
    fn an_empty_clean_says_nothing_matched() -> anyhow::Result<()> {
        let mut out = Vec::new();
        print_summary(&mut out, &CleanStats::default(), "//a:b")?;
        assert_eq!(
            String::from_utf8(out)?,
            "Nothing to clean: no cached entries match //a:b\n"
        );
        Ok(())
    }

    /// Parse a full `heph <args>` command line the way `main` does.
    fn parse(argv: &[&str]) -> Result<clap::ArgMatches, clap::Error> {
        crate::commands::Commands::augment_subcommands(clap::Command::new("heph"))
            .try_get_matches_from(argv)
    }

    #[test]
    fn a_bare_clean_is_refused_rather_than_wiping_the_cache() {
        // There is no whole-cache default. This command deletes, so the wipe
        // must be asked for. Clap answers the bare invocation with the help
        // text.
        let err = parse(&["heph", "tool", "clean"]).expect_err("a bare clean must not run");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn flags_without_a_selection_are_refused_too() {
        // `arg_required_else_help` only acts on a *completely* empty invocation,
        // so the flags-only case reaches `selection`. It has to fail there and
        // not fall back to a default.
        let err = selection(&args(None, None), &PkgBuf::from("some/pkg")).unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("missing TARGET_ADDRESS/LABEL"), "{chain}");
    }

    #[test]
    fn the_whole_cache_is_still_reachable_explicitly() {
        // The bare form is refused, but a full clean must stay possible. The
        // test uses `-e` because the equivalent `all //...` resolves its package
        // against the *process* cwd (see `args`). The e2e suite covers that one.
        let m = selection(&args(None, Some("//...")), &PkgBuf::from("")).unwrap();
        assert_eq!(m, Matcher::PackagePrefix(PkgBuf::from("")));
    }

    #[test]
    fn absolute_address_selects_exactly_that_target() {
        let m = selection(&args(Some("//foo/bar:baz"), None), &PkgBuf::from("")).unwrap();
        match m {
            Matcher::Addr(a) => {
                assert_eq!(a.package.as_str(), "foo/bar");
                assert_eq!(a.name, "baz");
            }
            other => panic!("expected Addr, got {other:?}"),
        }
    }

    #[test]
    fn colon_name_resolves_against_the_current_package() {
        let m = selection(&args(Some(":build"), None), &PkgBuf::from("cmd/server")).unwrap();
        match m {
            Matcher::Addr(a) => {
                assert_eq!(a.package.as_str(), "cmd/server");
                assert_eq!(a.name, "build");
            }
            other => panic!("expected Addr, got {other:?}"),
        }
    }

    #[test]
    fn a_variant_is_part_of_the_address() {
        let m = selection(
            &args(Some("//go/std:build@variant=race"), None),
            &PkgBuf::from(""),
        )
        .unwrap();
        match m {
            Matcher::Addr(a) => {
                assert_eq!(a.name, "build");
                assert_eq!(a.args.get("variant").map(String::as_str), Some("race"));
            }
            other => panic!("expected Addr, got {other:?}"),
        }
    }

    #[test]
    fn an_expression_selects_the_same_way_it_does_for_run() {
        let m = selection(
            &args(None, Some("//foo/... && !//foo/vendor/...")),
            &PkgBuf::from(""),
        )
        .unwrap();
        match m {
            Matcher::And(terms) => {
                assert_eq!(terms.len(), 2);
                assert!(matches!(terms[0], Matcher::PackagePrefix(_)));
                assert!(matches!(terms[1], Matcher::Not(_)));
            }
            other => panic!("expected And, got {other:?}"),
        }
    }

    #[test]
    fn a_label_expression_is_accepted_and_left_for_the_engine_to_resolve() {
        // The CLI only parses this one. `Engine::clean` answers it from the
        // graph.
        let m = selection(&args(None, Some("label(test)")), &PkgBuf::from("")).unwrap();
        assert!(matches!(m, Matcher::Label(_)), "got {m:?}");
    }

    #[test]
    fn positional_and_expr_are_mutually_exclusive() {
        // Enforced by clap, the same `conflicts_with` `run` and `query` use, so
        // the two selections can never both be live.
        let err =
            parse(&["heph", "tool", "clean", "//a:b", "-e", "//c/..."]).expect_err("must conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn a_bare_word_is_not_an_address() {
        // Same diagnostic `run` gives: a relative reference has to be
        // unmistakable.
        let err = selection(&args(Some("foo"), None), &PkgBuf::from("")).unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("relative references must start"), "{chain}");
    }
}
