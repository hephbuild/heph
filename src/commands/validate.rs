use crate::tui::session::SessionSlot;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use enclose::enclose;
use futures::TryStreamExt;
use hcore::diagnostic::{Diagnostic, Hint, SourceLoc, Stage};
use hcore::failure::FailureRecord;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::tool::codegen::gitignore::stale_messages;
use crate::commands::tool::codegen::status::{self as codegen_status, ItemKind, StatusReport};
use crate::commands::utils::package_matcher_or_all;
use crate::engine::error::{CancelledError, MultiError};
use crate::engine::request_state::RequestState;
use crate::engine::{Discovery, Engine, Gaps, get_root, gitignore};
use crate::htaddr::Addr;
use crate::htmatcher::{MatchResult, Matcher};
use crate::htpkg::PkgBuf;
use crate::pluginbuildfile::ShadowedChecks;
use crate::pluginbuildfile::scripted::PluginEvalFailed;
use crate::tui::failure_report::{RenderCtx, RenderMode, render_box};
use crate::tui::text::{Redact, WorkspaceRel};
use crate::tui::{self, App, AppContext, BufferedStdout, LogSink};

#[derive(clap::Args, Clone)]
#[command(override_usage = "heph validate\n       heph validate <PACKAGE_MATCHER>")]
pub struct ValidateArgs {
    /// Package matcher (e.g. //pkg/...); omit to validate the whole workspace
    #[arg(value_name = "PACKAGE_MATCHER")]
    pub matcher: Option<String>,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<ValidateView>,
}

/// `heph validate --json`: what the checks found. Printed whether or not they
/// passed; a problem still fails the command, as without `--json`. A target
/// that fails to resolve or link is a build failure, reported on stderr with
/// no document.
#[derive(Debug, Default, serde::Serialize, output::Record)]
pub struct ValidateView {
    /// One per problem that fails validation, in the order the text prints
    /// their boxes; empty when it passed.
    pub problems: Vec<ValidateProblem>,
    /// Findings that do not fail it: generated files local to this checkout,
    /// and a check skipped because validation is scoped.
    pub warnings: Vec<String>,
}

/// Which of `heph validate`'s checks found a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// Resolving and linking every target in scope.
    Link,
    /// `codegen = copy` outputs of two targets overlap.
    CodegenOverlap,
    /// The heph section of `.gitignore` is not what the targets emit.
    Gitignore,
    /// A provider lists facts its targets do not resolve to.
    ListedFacts,
    /// A target shadows a BUILD-file check target.
    ShadowedCheck,
    /// A Starlark plugin's modules do not evaluate.
    Plugin,
    /// The engine refused `.hephconfig` when it started: a remote cache
    /// whose scheme no configured plugin provides. No other check ran.
    Config,
}

/// One problem in `heph validate --json`: what its box says, in `heph run
/// --json`'s fields and with their meanings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct ValidateProblem {
    /// The check that found it. A failure several checks' walks met is
    /// reported once, under the first of them; a Starlark plugin that does
    /// not evaluate, under `plugin` whichever walk met it first.
    pub check: Check,
    /// The target it is about: a failure's culprit when that is a target,
    /// the target a finding names (for an overlap, the first of the two);
    /// null when it is about a file (`file`) or names neither.
    pub addr: Option<String>,
    /// The file it is about, workspace-relative: a source file that did not
    /// evaluate, or `.gitignore`; null otherwise.
    pub file: Option<String>,
    /// What is wrong, on one line. Its wording is not contract.
    pub error: String,
    /// The stage of the build that raised a failure, as `run --json`'s
    /// `stage`; null for a check's own finding, which no stage raised.
    pub stage: Option<Stage>,
    /// Where in a source file it was raised, as `run --json`'s `location`;
    /// null when it names no place.
    pub location: Option<SourceLoc>,
    /// What can be done about it, each with its kind, as `run --json`'s
    /// `hints`. A hint's wording is not contract.
    pub hints: Vec<Hint>,
    /// What `error` rests on, each on one line, as `run --json`'s `causes`.
    /// A cause's wording is not contract.
    pub causes: Vec<String>,
    /// A cap cut something from it (the message, its causes, a source line).
    pub truncated: bool,
    /// The engine boundary a failure crossed innermost, as `run --json`'s
    /// `boundary`; null when it crossed none, and for a finding.
    pub boundary: Option<String>,
}

impl ValidateView {
    /// The view of `problems`, with the `warnings` the checks printed. Text
    /// is cleaned as the boxes clean it: paths under the workspace relative
    /// to `rel`, control bytes escaped.
    fn new(problems: &[Shown], warnings: Vec<String>, rel: &WorkspaceRel) -> Self {
        let redact = Redact::default();
        let line = |text: &str| {
            crate::tui::text::message(&hcore::diagnostic::one_line(text), &redact, rel).into_owned()
        };
        let problems = problems
            .iter()
            .map(|p| match &p.what {
                What::Record(rec) => {
                    let facts = crate::tui::failure_report::json_facts(rec);
                    ValidateProblem {
                        check: p.check,
                        addr: rec.addr.clone(),
                        file: rec.file.clone(),
                        error: line(&rec.diagnostic.message),
                        stage: p.stage,
                        location: facts.location,
                        hints: facts
                            .hints
                            .into_iter()
                            .map(|h| Hint::new(h.kind, line(&h.text)))
                            .collect(),
                        causes: rec.causes.iter().map(|c| line(c)).collect(),
                        truncated: facts.truncated,
                        boundary: facts.boundary,
                    }
                }
                What::Error(e) => ValidateProblem {
                    check: p.check,
                    addr: None,
                    file: None,
                    error: line(&hplugin::diagnostic::cause_frames(e).join(": ")),
                    stage: None,
                    location: None,
                    hints: Vec::new(),
                    causes: Vec::new(),
                    truncated: false,
                    boundary: None,
                },
            })
            .collect();
        Self { problems, warnings }
    }
}

/// One problem, as both the text and `--json` show it.
#[derive(Debug)]
pub struct Shown {
    check: Check,
    /// The stage that raised a failure; `None` for a finding.
    stage: Option<Stage>,
    what: What,
}

#[derive(Debug)]
enum What {
    /// A record drawn as `heph run` draws a failure's box.
    Record(Box<FailureRecord>),
    /// A failure no target or file is blamed for, which names none: drawn
    /// as `heph run` draws such an error.
    Error(anyhow::Error),
}

/// `heph validate` found problems: one box each, as `heph run` draws a
/// failure's, then their count.
#[derive(Debug)]
pub struct ValidationFailed {
    problems: Vec<Shown>,
    /// The workspace, where an excerpt's file is read from.
    root: PathBuf,
}

impl ValidationFailed {
    /// What the error prints: each problem's box, a blank line between two,
    /// then the count, with paths under the workspace relative to `rel`.
    pub fn render(&self, color: bool, rel: &WorkspaceRel) -> String {
        let ctx = RenderCtx {
            color,
            rel: rel.clone(),
            source_root: Some(self.root.clone()),
            mode: RenderMode::Line,
            ..RenderCtx::default()
        };
        let mut out = String::new();
        for (i, p) in self.problems.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            match &p.what {
                What::Record(rec) => out.push_str(&render_box(rec, &ctx)),
                What::Error(e) => {
                    out.push_str(
                        &crate::commands::errors::render_anyhow_in(e, color, rel)
                            .unwrap_or_default(),
                    );
                }
            }
        }
        out.push_str(&format!("\nerror: {self}\n"));
        out
    }
}

impl std::fmt::Display for ValidationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.problems.len();
        write!(
            f,
            "validation failed: {n} problem{}",
            if n == 1 { "" } else { "s" }
        )
    }
}

impl std::error::Error for ValidationFailed {}

struct ValidateApp {
    validate: Validate,
    fail_fast: bool,
    out: output::JsonArgs<ValidateView>,
}

/// What validate checks, and against which engine.
struct Validate {
    engine: Arc<Engine>,
    /// Targets to validate — whole workspace or the user-scoped matcher.
    matcher: Matcher,
    /// True when the user passed a matcher; the gitignore check is then skipped.
    scoped: bool,
    root: PathBuf,
    /// The buildfile provider's record of shadowed check targets.
    shadowed: ShadowedChecks,
}

#[async_trait]
impl App for ValidateApp {
    type Output = ();
    type TuiView = crate::tui::TuiProgressView;
    type CiView = crate::tui::CiProgressView;

    fn tui_view(&self) -> Self::TuiView {
        crate::tui::TuiProgressView::new("Validating targets".to_string())
    }

    fn ci_view(&self) -> Self::CiView {
        crate::tui::CiProgressView::new("Validating targets".to_string())
    }

    async fn run(self, ctx: AppContext) -> anyhow::Result<()> {
        let ValidateApp {
            validate,
            fail_fast,
            out: json,
        } = self;
        let rs = validate
            .engine
            .new_state_with_events(fail_fast, ctx.event_sender());
        // One sink for the link and overlap walks: a candidate both skip counts
        // once. The `.gitignore` check stays complete, because an incomplete set
        // would report a correct file as out of date.
        let gaps = Gaps::new(crate::htquery::format(&validate.matcher));
        let discovery = Discovery::keep_going_unless(fail_fast, &gaps);

        let root = validate.root.clone();
        if json.enabled() {
            // Stdout holds only the document, so the warnings go into it.
            let warnings = std::sync::Mutex::new(Vec::new());
            let res = validate
                .check(&rs, discovery, &|line: &str| {
                    if let Ok(mut w) = warnings.lock() {
                        w.push(line.to_owned());
                    }
                })
                .await;
            let cancelled = || rs.ctoken().is_cancelled();
            let rel = ctx.session().workspace_rel();
            return crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |problems| {
                let warnings = warnings.into_inner().unwrap_or_default();
                json.record(&ValidateView::new(&problems, warnings, &rel), &cancelled)?;
                failed(problems, root)
            })
            .await;
        }

        let out = BufferedStdout::new(&ctx);
        let res = validate
            .check(&rs, discovery, &|line: &str| out.println(line))
            .await;
        out.close().await;

        crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |problems| {
            failed(problems, root)
        })
        .await
    }
}

/// The problem to show when the engine refused `.hephconfig` with `e`. Only one
/// refusal is a problem that `--json` reports: a remote cache whose scheme no
/// configured plugin provides. Its remedy is an `add_cache_plugin` hint.
/// `None` for any other failure, which stays a failure of the command.
fn config_refused(e: &anyhow::Error) -> Option<Shown> {
    let missing = e
        .chain()
        .find_map(|c| c.downcast_ref::<crate::engine::MissingCacheBackend>())?;
    let mut rec = FailureRecord::new(
        Diagnostic::new(Stage::Config, missing.headline()).with_hint(missing.hint()),
    );
    rec.file = Some(HEPHCONFIG.to_owned());
    Some(Shown {
        check: Check::Config,
        stage: Some(Stage::Config),
        what: What::Record(Box::new(rec)),
    })
}

/// `Ok` when there are no `problems`, else the error that prints them.
fn failed(problems: Vec<Shown>, root: PathBuf) -> anyhow::Result<()> {
    if problems.is_empty() {
        return Ok(());
    }
    Err(ValidationFailed { problems, root }.into())
}

impl Validate {
    /// Every check, in order, on `rs`: the body of [`ValidateApp::run`]
    /// without the TUI. Warnings go to `println`; the problems come back,
    /// each once, in order. `Err` is a cancellation.
    async fn check(
        &self,
        rs: &Arc<RequestState>,
        discovery: Discovery,
        println: &(dyn Fn(&str) + Sync),
    ) -> anyhow::Result<Vec<Shown>> {
        let Validate {
            engine,
            matcher,
            scoped,
            root,
            shadowed,
        } = self;
        let scoped = *scoped;

        // A scoped validation looks for overlaps in the user's matcher. Otherwise
        // the selector is the one the `.gitignore` check uses: every target with
        // an output in the tree.
        let overlap_matcher = if scoped {
            matcher.clone()
        } else {
            Matcher::TreeOutputTo(PkgBuf::from(""))
        };

        async {
            // Each check must run to completion before the next begins.
            //
            // Each one drives its own `Engine::query` walk. The `MatchShrug` arm
            // of a walk resolves candidates on a *speculative* `RequestState`,
            // whose cycle check walks the breadcrumbs of one chain instead of
            // the shared `DepDag`. That is sound only while one such chain
            // exists at a time. `Engine::query` guarantees this within one walk,
            // because the arm sits in the consumer of the walk's own fan-out. It
            // cannot guarantee it across walks.
            //
            // Two chains at once cannot see each other, which has two results:
            //
            // - `mem_spec` and `mem_def` are shared and keyed by addr, so the
            //   chain that creates the cell decides which provider resolved the
            //   addr. `hashin` folds `def.driver`, so the race picks the cache
            //   key.
            // - Two chains that resolve each other close a cycle that neither
            //   can see. The engine then gives up one look (`look_at`), and the
            //   matches can depend on timing.
            //
            // Both can happen here. In an unscoped validation, checks 2 and 3 run
            // the *same* `TreeOutputTo("")` matcher, which shrugs at the addr
            // *and* the spec level. So both walks drive `get_spec` and `get_def`
            // speculatively over the whole workspace.
            //
            // Running them in series costs much less than one full walk each:
            // they share this request's memoizers, so a later walk hits the cells
            // that the first one filled.
            //
            // Every result is bound instead of propagated with `?`, so a failing
            // check does not stop the others and every problem is reported at
            // once.

            // 1. Link every in-scope target: parse + resolve its runtime inputs.
            //    Nothing is executed: this proves that the graph is well-formed.
            //    Each failure keeps the target it was met at.
            let link_res: Vec<Problem> = async {
                let addrs: Vec<Addr> = match Arc::clone(engine)
                    .query(rs.clone(), matcher, discovery.clone())
                    .try_collect()
                    .await
                {
                    Ok(addrs) => addrs,
                    Err(e) => return walked(Check::Link, e),
                };
                // Where a failure's path starts, as a run's selection.
                for addr in &addrs {
                    rs.mark_requested(addr);
                }
                let futs = addrs.iter().map(|addr| {
                    enclose!((engine, rs, addr) async move {
                        // `None` is a listed candidate that has no graph of its
                        // own to link, because it does not resolve standalone.
                        // Go's per-platform variants, for example, resolve only
                        // as deps in a context. A family, a target with a
                        // required param, has no def to link either: validate
                        // binds no params, so it skips the family instead of
                        // reporting its `FamilyUnbound`.
                        //
                        // This does not use a `query_*` stream, because a stream
                        // stops at the first failure and the fan-out below
                        // reports *every* one.
                        let Some(def) = Arc::clone(&engine).walk_def(rs.clone(), &addr).await?
                        else {
                            return Ok(());
                        };
                        Arc::clone(&engine)
                            .link(rs.clone(), Arc::clone(&def.target_def))
                            .await?;
                        Ok::<(), anyhow::Error>(())
                    })
                });
                // Always aggregate: validate reports every broken target, not
                // just the first one to fail. This fan-out can be concurrent: it
                // resolves real deps on `rs`, not speculative candidates, so it
                // starts no speculative chain.
                let results = futures::future::join_all(futs).await;
                addrs
                    .iter()
                    .zip(results)
                    .filter_map(|(addr, res)| {
                        Some(Problem::Walked(Walked {
                            check: Check::Link,
                            at: Some(addr.clone()),
                            error: res.err()?,
                        }))
                    })
                    .collect()
            }
            .await;

            // 1b. Every Starlark plugin evaluates. Evaluation is lazy (a
            //    broken plugin fails at its first call), so the link walk
            //    met only the plugins its BUILD files call. This check forces
            //    the rest. It runs after the link walk, so a plugin that a
            //    BUILD file called keeps the module the provider evaluated. A
            //    failure that the walk already met is then one problem, with
            //    the same culprit module.
            let plugin_res = plugin_problems(engine, rs).await;

            // 2. Detect overlapping `codegen = copy` outputs.
            let overlap_res = Arc::clone(engine)
                .codegen_copy_overlaps(rs.clone(), &overlap_matcher, discovery.clone())
                .await;

            // 3. The codegen checks (whole-workspace runs only). Their walk
            //    skips nothing, so it fails on every package that the other
            //    walks skip. Each one is a problem of its own, unless
            //    `--fail-fast` (the walks run complete) stops at the first.
            let codegen = if scoped {
                CodegenFindings::default()
            } else {
                let fail_fast = matches!(discovery, Discovery::Complete);
                codegen_findings(engine, rs, root, fail_fast).await
            };
            let CodegenFindings {
                failures: gitignore_res,
                warnings: local_warnings,
            } = codegen;

            // 4. Every provider lists exactly the facts its targets resolve to,
            //    and lists only what it resolves: no listing, with facts or
            //    without, names a target that refuses its args. The walks
            //    trust a listed No and skip a refused listing; this checks both.
            let listed_facts_res = Arc::clone(engine)
                .listed_fact_mismatches(rs.clone(), matcher, discovery.clone())
                .await
                .map(|mismatches| {
                    mismatches
                        .iter()
                        .map(|m| found(Check::ListedFacts, Some(m.addr()), None, m.to_string()))
                        .collect()
                });

            // 5. No target shadows a BUILD-file check target. The provider
            //    records each as it lists a package, and check 1's walk listed
            //    every package in scope. Run and query never read the record.
            let shadowed_res = Ok(shadowed_check_problems(shadowed, matcher));

            let overlap_res = overlap_res.map(|overlaps| {
                overlaps
                    .iter()
                    .map(|o| {
                        let message = format!(
                            "codegen=copy outputs overlap: `{}` ({}) and `{}` ({})",
                            o.a.shown,
                            o.a.addr.format(),
                            o.b.shown,
                            o.b.addr.format()
                        );
                        found(Check::CodegenOverlap, Some(&o.a.addr), None, message)
                    })
                    .collect()
            });
            let gitignore_res = gitignore_res.map(|messages| {
                messages
                    .into_iter()
                    .map(|m| found(Check::Gitignore, None, Some(GITIGNORE), m))
                    .collect()
            });
            for w in &local_warnings {
                println(w);
            }

            let mut problems = link_res;
            for (check, res) in [
                (Check::CodegenOverlap, overlap_res),
                (Check::Gitignore, gitignore_res),
                (Check::ListedFacts, listed_facts_res),
                (Check::ShadowedCheck, shadowed_res),
                (Check::Plugin, plugin_res),
            ] {
                match res {
                    Ok(found) => problems.extend(found),
                    Err(e) => problems.extend(walked(check, e)),
                }
            }
            let shown = self.show(rs, dedupe_problems(problems)).await?;

            // Success prints nothing; only the scoped-skip warning is emitted.
            if scoped && shown.is_empty() {
                println("warning: skipped .gitignore freshness check (validation is scoped)");
            }
            Ok(shown)
        }
        .await
    }

    /// `problems` as they are shown: a walked failure as the record `heph
    /// run` would box, blamed from the target it was met at. A cancellation is
    /// not a problem. `Err` when there were only cancellations.
    async fn show(
        &self,
        rs: &Arc<RequestState>,
        problems: Vec<Problem>,
    ) -> anyhow::Result<Vec<Shown>> {
        let mut shown = Vec::with_capacity(problems.len());
        let mut stopped = false;
        for p in problems {
            match p {
                Problem::Found(check, rec) => shown.push(Shown {
                    check,
                    stage: None,
                    what: What::Record(rec),
                }),
                Problem::Walked(w) if crate::commands::errors::is_cancelled(&w.error) => {
                    stopped = true;
                }
                Problem::Walked(w) => {
                    // An error that was entered through no target is blamed on
                    // the culprit its chain names. That is a file that did not
                    // evaluate while a complete walk scanned a package.
                    let rec = match w.entry() {
                        Some(at) => Some(
                            crate::engine::failure_record_of(&self.engine, rs, at, &w.error).await,
                        ),
                        None => crate::engine::walk_failure_record(rs, &w.error),
                    };
                    let Walked { check, error, .. } = w;
                    shown.push(match rec {
                        Some(rec) => Shown {
                            check,
                            stage: Some(rec.diagnostic.stage),
                            what: What::Record(Box::new(rec)),
                        },
                        None => Shown {
                            check,
                            stage: None,
                            what: What::Error(error),
                        },
                    });
                }
            }
        }
        if stopped && shown.is_empty() {
            return Err(CancelledError.into());
        }
        Ok(shown)
    }
}

/// The file the `.gitignore` check reads, workspace-relative.
const GITIGNORE: &str = ".gitignore";
/// The file a [`Check::Config`] problem is about.
const HEPHCONFIG: &str = ".hephconfig";

/// A check's own finding about `addr` or `file`: a record with `message`
/// and nothing else, so its box is a header and the message.
fn finding(addr: Option<&Addr>, file: Option<&str>, message: String) -> FailureRecord {
    // The stage is never shown: no renderer reads a record's stage, and
    // `--json` reads a finding's (null) from its `Shown`.
    let mut rec = FailureRecord::new(Diagnostic::new(Stage::Link, message));
    rec.addr = addr.map(Addr::format);
    rec.file = file.map(str::to_owned);
    rec
}

/// [`finding`], found by `check`.
fn found(check: Check, addr: Option<&Addr>, file: Option<&str>, message: String) -> Problem {
    Problem::Found(check, Box::new(finding(addr, file, message)))
}

/// Every Starlark plugin of `engine` evaluated ([`evaluate_plugins`]), off
/// the runtime's workers: each one that does not is a problem, raised as
/// its first call would raise it. Cancelled with `rs`.
///
/// [`evaluate_plugins`]: crate::pluginbuildfile::scripted::evaluate_plugins
async fn plugin_problems(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
) -> anyhow::Result<Vec<Problem>> {
    let registry = engine.function_registry();
    let schemas: hplugin::driver::DriverSchemas = engine
        .driver_names()
        .into_iter()
        .filter_map(|name| Some((name.clone(), engine.driver_schema(&name)?)))
        .collect();
    let token = rs.ctoken().clone();
    let errors = tokio::task::spawn_blocking(move || {
        crate::pluginbuildfile::scripted::evaluate_plugins(
            &registry,
            &schemas,
            Arc::new(move || token.is_cancelled()),
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("evaluating the Starlark plugins: {e}"))?;
    Ok(errors
        .into_iter()
        .map(|error| {
            Problem::Walked(Walked {
                check: Check::Plugin,
                at: None,
                error,
            })
        })
        .collect())
}

/// A check's walk failed: each member of an aggregate one problem.
fn walked(check: Check, e: anyhow::Error) -> Vec<Problem> {
    let walked = |error| {
        Problem::Walked(Walked {
            check,
            at: None,
            error,
        })
    };
    match e.downcast::<MultiError>() {
        Ok(MultiError(inner)) => inner.into_iter().map(walked).collect(),
        Err(e) => vec![walked(e)],
    }
}

/// What `validate`'s codegen checks found.
#[derive(Debug)]
pub struct CodegenFindings {
    /// What fails validation: one message per stale-section reason (a line
    /// no target emits, a missing one, the old marker, a malformed section).
    pub failures: anyhow::Result<Vec<String>>,
    /// Findings local to this checkout, printed as warnings.
    pub warnings: Vec<String>,
}

impl Default for CodegenFindings {
    fn default() -> Self {
        Self {
            failures: Ok(Vec::new()),
            warnings: Vec::new(),
        }
    }
}

/// `validate`'s codegen checks. Only a stale section fails: it is what the
/// commit decides, and a line whose target is missing is stale because no def
/// emits it. Everything else `codegen status` lists is local to this checkout
/// and only warned about; `validate` reads and settles nothing.
///
/// A walk that cannot read the whole workspace fails the stale-section
/// check: at its first failure under `fail_fast`, else with every failure,
/// one [`MultiError`] member each.
pub async fn codegen_findings(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    root: &Path,
    fail_fast: bool,
) -> CodegenFindings {
    let failures: anyhow::Result<Vec<String>> = async {
        let entries = Arc::clone(engine)
            .codegen_copy_gitignore_patterns(
                rs.clone(),
                &Matcher::TreeOutputTo(PkgBuf::from("")),
                fail_fast,
            )
            .await?;
        let existing = crate::commands::tool::codegen::read_gitignore(root)?;
        // No codegen target and no section to keep fresh: a workspace that
        // never used codegen passes without a `.gitignore`. A section left
        // behind by targets that are gone is still checked.
        if entries.is_empty() && !gitignore::has_markers(&existing) {
            return Ok(Vec::new());
        }
        Ok(stale_messages(
            &gitignore::diff_section(&existing, &entries).reasons,
        ))
    }
    .await;
    // Serial with the check above, for the reason `run` gives.
    let opts = codegen_status::Options::VALIDATE;
    let warnings = match codegen_status::status(engine, rs, opts).await {
        Ok(report) => local_findings_warnings(&report),
        Err(e) => vec![format!(
            "warning: could not list codegen findings: {e:#}; run heph tool codegen status"
        )],
    };
    CodegenFindings { failures, warnings }
}

/// The warnings `validate` prints for findings local to this checkout: one line
/// per item, then one that points at `heph tool codegen status`. Two kinds of
/// item that `codegen status` lists are left out:
/// - a stale section, which fails instead;
/// - a target or package that did not resolve. The link check already fails on
///   it, and each cause is reported once.
fn local_findings_warnings(report: &StatusReport) -> Vec<String> {
    let mut out: Vec<String> = report
        .items
        .iter()
        .filter(|i| !matches!(i.kind, ItemKind::SectionStale | ItemKind::Unresolved))
        .map(|i| {
            let head = i.path.as_deref().or(i.package.as_deref()).unwrap_or("");
            format!(
                "warning: codegen: {head}: {} ({})",
                i.detail,
                i.kind.as_str()
            )
        })
        .collect();
    if !out.is_empty() {
        out.push(format!(
            "warning: {} generated file finding{} local to this checkout; run heph tool codegen status",
            out.len(),
            if out.len() == 1 { "" } else { "s" }
        ));
    }
    out
}

/// One problem per check target that a target in `matcher`'s scope shadows,
/// in package order. Empty without the buildfile plugin, which is the only
/// writer of `shadowed`.
fn shadowed_check_problems(shadowed: &ShadowedChecks, matcher: &Matcher) -> Vec<Problem> {
    shadowed
        .all()
        .iter()
        .filter(|s| !matches!(matcher.matches_addr(&s.addr), MatchResult::MatchNo))
        .map(|s| {
            let mut rec = finding(Some(&s.addr), None, s.problem());
            // Where it was declared, as the provider recorded it: the box's
            // excerpt and `--json`'s `location`.
            rec.diagnostic.location = s.declared_at.clone();
            Problem::Found(Check::ShadowedCheck, Box::new(rec))
        })
        .collect()
}

/// One problem a validate check reported.
#[derive(Debug)]
enum Problem {
    /// A check's own finding: never merged with another.
    Found(Check, Box<FailureRecord>),
    /// An error a walk hit, deduped by [`dedupe_by_cause`].
    Walked(Walked),
}

/// An error a check's walk hit.
#[derive(Debug)]
struct Walked {
    check: Check,
    /// The target the walk met it at: the link check's in-scope target.
    /// `None` for another check's walk, which names none.
    at: Option<Addr>,
    error: anyhow::Error,
}

impl Walked {
    /// The target the walk entered its error through: the one it met it at,
    /// else the innermost target the error's stage frames name.
    ///
    /// An error with such a target is drawn with how the request reached its
    /// culprit ([`failure_record_of`](crate::engine::failure_record_of)): the
    /// record's path, and for a file that did not evaluate, the "evaluated
    /// while looking up …" row. An error without one comes from a package scan
    /// ([`walk_failure_record`](crate::engine::walk_failure_record)) and is
    /// drawn with neither.
    fn entry(&self) -> Option<&Addr> {
        self.at
            .as_ref()
            .or_else(|| hplugin::diagnostic::innermost_stage_frame(&self.error).map(|s| &s.addr))
    }
}

/// `problems`, in order, with the walked errors deduped
/// ([`dedupe_by_cause`]) and each finding kept. A walked problem keeps the
/// place and the check of its first arrival, and the target and error of
/// the arrival [`dedupe_by_cause`] chose.
fn dedupe_problems(problems: Vec<Problem>) -> Vec<Problem> {
    let mut walked: Vec<Option<Walked>> = Vec::new();
    // Per walked error, its place in `out`.
    let mut place: Vec<usize> = Vec::new();
    let mut out: Vec<Option<Problem>> = Vec::with_capacity(problems.len());
    for p in problems {
        match p {
            Problem::Found(..) => out.push(Some(p)),
            Problem::Walked(w) => {
                place.push(out.len());
                walked.push(Some(w));
                out.push(None);
            }
        }
    }
    let kept = {
        let arrivals: Vec<(&anyhow::Error, bool)> = walked
            .iter()
            .flatten()
            .map(|w| (&w.error, w.entry().is_some()))
            .collect();
        dedupe_by_cause(&arrivals)
    };
    for (first, chosen) in kept {
        let Some(check) = walked.get(first).and_then(Option::as_ref).map(|w| w.check) else {
            continue;
        };
        let Some(w) = walked.get_mut(chosen).and_then(Option::take) else {
            continue;
        };
        // A plugin that does not evaluate is the plugin check's, whichever
        // walk met it first through a BUILD file's call.
        let check = if innermost_cause_is::<PluginEvalFailed>(&w.error) {
            Check::Plugin
        } else {
            check
        };
        if let Some(slot) = place.get(first).and_then(|&i| out.get_mut(i)) {
            *slot = Some(Problem::Walked(Walked { check, ..w }));
        }
    }
    out.into_iter().flatten().collect()
}

/// Whether `e`'s innermost cause, the one [`ProblemKind`] keys, is a `T`.
fn innermost_cause_is<T: std::error::Error + 'static>(e: &anyhow::Error) -> bool {
    crate::hmemoizer::frames(e)
        .last()
        .is_some_and(|f| f.error().is::<T>())
}

/// What makes two walked errors one problem. All of it is typed, never an
/// error's text: two different problems can have the same text.
#[derive(PartialEq, Eq, Hash)]
enum ProblemKey {
    /// An error the engine blames on a culprit
    /// ([`crate::engine::culprit_on_chain`]).
    Blamed {
        culprit: hplugin::error::Culprit,
        /// The innermost frame's error, by its type.
        cause: ProblemKind,
        /// The innermost diagnostic's declared location: its file, and its
        /// line and column when it has a position.
        location: Option<(String, Option<(u32, u32)>)>,
    },
    /// A culprit-less error, by its innermost stage frame.
    Staged {
        boundary: std::mem::Discriminant<hplugin::diagnostic::Boundary>,
        addr: Addr,
    },
    /// A culprit-less error with no stage frame: alone, by its position.
    Alone(usize),
}

/// A blamed problem's innermost error, by its type: the types `heph
/// validate` meets as a walk's innermost cause. A type one culprit can raise
/// more than once for different reasons (two missing deps, two malformed
/// addresses) carries the fields that tell them apart. One cause raised
/// twice, as two objects, keys the same.
#[derive(PartialEq, Eq, Hash)]
enum ProblemKind {
    /// A located [`Diagnostic`](hplugin::diagnostic::Diagnostic): an eval
    /// or parse error, named by the key's location.
    Diagnostic,
    /// A dep that does not exist, under its declarer's `MissingDep`.
    TargetNotFound(Addr),
    DriverNotFound(String),
    Cycle(Vec<Addr>),
    AddrParse {
        input: String,
        column: usize,
    },
    UnknownOptions(Vec<String>),
    /// A Starlark plugin whose modules did not evaluate, by the plugin and
    /// the module it failed in. A failed evaluation is not kept, so the plugin
    /// check evaluates it again and raises another object than a BUILD file's
    /// call did. Its diagnostic has no location to key on, since a plugin
    /// module is no workspace file.
    PluginEval {
        plugin: String,
        module: String,
    },
    /// Any other type, and a diagnostic with no location: the address of
    /// the error object, so it merges only with itself. A cause a memoizer
    /// shares is one object however many paths reach it.
    Object(usize),
}

impl ProblemKind {
    fn of(e: &(dyn std::error::Error + 'static)) -> Self {
        use hplugin::error::{CycleError, DriverNotFound, TargetNotFoundError};
        if let Some(d) = e.downcast_ref::<hplugin::diagnostic::Diagnostic>()
            && d.location.is_some()
        {
            return Self::Diagnostic;
        }
        if let Some(nf) = e.downcast_ref::<TargetNotFoundError>() {
            return Self::TargetNotFound(nf.addr.clone());
        }
        if let Some(d) = e.downcast_ref::<DriverNotFound>() {
            return Self::DriverNotFound(d.driver.clone());
        }
        if let Some(c) = e.downcast_ref::<CycleError>() {
            return Self::Cycle(c.path.clone());
        }
        if let Some(p) = e.downcast_ref::<crate::htaddr::AddrParseError>() {
            return Self::AddrParse {
                input: p.input.clone(),
                column: p.column,
            };
        }
        if let Some(u) = e.downcast_ref::<crate::htspec::UnknownOptions>() {
            return Self::UnknownOptions(u.keys.clone());
        }
        if let Some(p) = e.downcast_ref::<PluginEvalFailed>()
            && let Some(module) = p.module()
        {
            return Self::PluginEval {
                plugin: p.plugin().to_owned(),
                module: module.to_owned(),
            };
        }
        Self::Object(std::ptr::from_ref(e).cast::<()>().addr())
    }
}

/// `e`'s [`ProblemKey`]; `at` is its position, for an error with nothing
/// typed to key it on.
fn problem_key(e: &anyhow::Error, at: usize) -> ProblemKey {
    if let Some(culprit) = crate::engine::culprit_on_chain(e) {
        let cause = crate::hmemoizer::frames(e)
            .last()
            .map_or(ProblemKind::Object(0), |f| ProblemKind::of(f.error()));
        let location = crate::hmemoizer::innermost::<hplugin::diagnostic::Diagnostic>(e)
            .and_then(|d| d.location.as_ref())
            .map(|l| (l.file.clone(), l.at.map(|at| (at.line, at.col))));
        return ProblemKey::Blamed {
            culprit,
            cause,
            location,
        };
    }
    match hplugin::diagnostic::innermost_stage_frame(e) {
        Some(s) => ProblemKey::Staged {
            boundary: std::mem::discriminant(&s.boundary),
            addr: s.addr.clone(),
        },
        None => ProblemKey::Alone(at),
    }
}

/// One error per problem, keyed by [`ProblemKey`]. The link walk reaches a
/// broken target from each target that depends on it, and the other checks
/// walk the workspace again, so one cause arrives once per path. Each problem
/// keeps the place of its first arrival in `arrivals`, and the arrival that
/// says most about it:
/// - One entered through a target (each arrival's `bool`,
///   [`Walked::entry`]) wins over one entered through none, whatever their
///   order: only it draws how the request reached the culprit. The length of
///   the chain cannot decide this. A package scan reaches a file that did not
///   evaluate through no target, and its chain is shorter than that of the
///   link walk, which came through the target that looked the file up.
/// - Among those equal on that, the shortest chain wins. It is the culprit's
///   own error when the walk reached it.
///
/// One `(first, chosen)` pair of indexes into `arrivals` per problem, in
/// order of first arrival.
fn dedupe_by_cause(arrivals: &[(&anyhow::Error, bool)]) -> Vec<(usize, usize)> {
    // Every key is made while all of `arrivals` is alive (borrowed), so two
    // errors' causes have one address only when they are one object:
    // comparing an `Object` cause compares objects, never freed memory.
    //
    // Beside each key is the arrival's rank. The lowest is kept: entered
    // through a target first, then the shortest chain.
    let keys: Vec<(ProblemKey, (bool, usize))> = arrivals
        .iter()
        .enumerate()
        .map(|(i, &(e, entered))| {
            (
                problem_key(e, i),
                (!entered, crate::hmemoizer::frames(e).len()),
            )
        })
        .collect();
    // Per problem: where it first arrived, which arrival is kept, its rank.
    let mut kept: Vec<(usize, usize, (bool, usize))> = Vec::with_capacity(arrivals.len());
    let mut seen: std::collections::HashMap<ProblemKey, usize> =
        std::collections::HashMap::with_capacity(arrivals.len());
    for (i, (key, rank)) in keys.into_iter().enumerate() {
        match seen.get(&key).and_then(|&k| kept.get_mut(k)) {
            Some(k) if rank < k.2 => (k.1, k.2) = (i, rank),
            Some(_) => {}
            None => {
                seen.insert(key, kept.len());
                kept.push((i, i, rank));
            }
        }
    }
    kept.into_iter()
        .map(|(first, chosen, _)| (first, chosen))
        .collect()
}

/// What [`validate_workspace_at`] found.
#[derive(Debug)]
pub struct Validated {
    /// The problems and warnings, as `--json` reports them.
    pub view: ValidateView,
    /// What the command prints on stderr for the problems, without color,
    /// paths relative to the workspace; `None` when it passed.
    pub text: Option<String>,
}

/// Every check `heph validate` runs on the whole workspace at `root`, with
/// the engine `heph validate` builds there: the problems that fail it and the
/// warnings it printed, as `--json` reports them, and the problems' text.
/// For tests.
pub async fn validate_workspace_at(root: &Path) -> anyhow::Result<Validated> {
    let (engine, _shutdown, shadowed) =
        match bootstrap::new_validate_engine_at(root, &GlobalOptions::default(), None) {
            Ok(built) => built,
            Err(e) => {
                let problem = config_refused(&e).ok_or(e)?;
                let rel = WorkspaceRel::workspace(root);
                let problems = vec![problem];
                return Ok(Validated {
                    view: ValidateView::new(&problems, Vec::new(), &rel),
                    text: Some(
                        ValidationFailed {
                            problems,
                            root: root.to_path_buf(),
                        }
                        .render(false, &rel),
                    ),
                });
            }
        };
    validate_engine_at(engine, root, shadowed).await
}

/// [`validate_workspace_at`] with `engine`, over its workspace at `root`,
/// and the shadow record its buildfile provider writes (an empty one
/// without that provider). For tests.
pub async fn validate_engine_at(
    engine: Arc<Engine>,
    root: &Path,
    shadowed: ShadowedChecks,
) -> anyhow::Result<Validated> {
    let validate = Validate {
        engine: Arc::clone(&engine),
        matcher: Matcher::PackagePrefix(PkgBuf::from("")),
        scoped: false,
        root: root.to_path_buf(),
        shadowed,
    };
    let gaps = Gaps::new(crate::htquery::format(&validate.matcher));
    let warnings = std::sync::Mutex::new(Vec::new());
    let problems = validate
        .check(
            &engine.new_state(),
            Discovery::keep_going_unless(false, &gaps),
            &|line: &str| {
                if let Ok(mut w) = warnings.lock() {
                    w.push(line.to_owned());
                }
            },
        )
        .await?;
    let warnings = warnings.into_inner().unwrap_or_default();
    let rel = WorkspaceRel::workspace(root);
    let view = ValidateView::new(&problems, warnings, &rel);
    let text = (!problems.is_empty()).then(|| {
        ValidationFailed {
            problems,
            root: root.to_path_buf(),
        }
        .render(false, &rel)
    });
    Ok(Validated { view, text })
}

pub fn execute(
    args: &ValidateArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: ValidateArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let root = get_root()?;
    let scoped = args.matcher.is_some();
    let matcher = package_matcher_or_all(args.matcher.as_deref())?;
    let (engine, shutdown, shadowed) = match bootstrap::new_validate_engine(&global, session) {
        Ok(built) => built,
        // A refusal of `.hephconfig` that `config_refused` knows is a problem
        // like those of the checks (exit 1, its box on stderr), and the
        // document lists it. No check ran. Any other failure stays a failure
        // of the command.
        Err(e) => {
            let problem = config_refused(&e).ok_or(e)?;
            let problems = vec![problem];
            if args.out.enabled() {
                let view = ValidateView::new(&problems, Vec::new(), &session.workspace_rel());
                args.out.record(&view, &|| false)?;
            }
            return failed(problems, root);
        }
    };
    let app = ValidateApp {
        validate: Validate {
            engine,
            matcher,
            scoped,
            root,
            shadowed,
        },
        fail_fast: global.fail_fast,
        out: args.out.clone(),
    };
    // Under the output flags stdout carries only the record.
    let interactive = tui::should_use_tui(global.no_tui) && !args.out.enabled();
    tui::run_app_with(
        app,
        sink,
        session,
        interactive,
        args.dashboard.dashboard,
        shutdown,
    )
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        Check, ItemKind, Problem, Shown, StatusReport, ValidateView, ValidationFailed, Walked,
        What, local_findings_warnings,
    };
    use crate::commands::tool::codegen::status::StatusItem;
    use crate::engine::error::MultiError;
    use crate::htaddr::parse_addr;
    use crate::tui::text::WorkspaceRel;
    use anyhow::Context as _;
    use hcore::failure::FailureRecord;
    use hplugin::diagnostic::Boundary;

    /// A walked error as a check returns it: `cause` under a stage frame
    /// at `boundary` for `addr`.
    fn staged(cause: anyhow::Error, boundary: Boundary, addr: &str) -> anyhow::Error {
        hplugin::diagnostic::with_stage(cause, boundary, &parse_addr(addr).expect("addr"))
    }

    /// `error`, walked by the link check at no target.
    fn walked(error: anyhow::Error) -> Problem {
        Problem::Walked(Walked {
            check: Check::Link,
            at: None,
            error,
        })
    }

    /// What validate reports of the walked errors `errs`.
    fn kept(errs: Vec<anyhow::Error>) -> Vec<anyhow::Error> {
        super::dedupe_problems(errs.into_iter().map(walked).collect())
            .into_iter()
            .filter_map(|p| match p {
                Problem::Walked(w) => Some(w.error),
                Problem::Found(..) => None,
            })
            .collect()
    }

    /// The walked error `p` holds.
    fn walked_error(p: &Problem) -> &anyhow::Error {
        match p {
            Problem::Walked(w) => &w.error,
            Problem::Found(..) => panic!("a finding, not a walked error: {p:?}"),
        }
    }

    /// The record of the finding `p`.
    fn found_record(p: &Problem) -> &FailureRecord {
        match p {
            Problem::Found(_, rec) => rec,
            Problem::Walked(_) => panic!("a walked error, not a finding: {p:?}"),
        }
    }

    /// How many problems `errs` comes down to.
    fn deduped(errs: Vec<anyhow::Error>) -> usize {
        kept(errs).len()
    }

    /// Two problems of one culprit whose innermost text happens to be the
    /// same are two problems, not one.
    #[test]
    fn dedupe_keeps_two_problems_whose_text_matches() {
        let a = staged(anyhow::anyhow!("boom"), Boundary::GetDef, "//c:t");
        let b = staged(anyhow::anyhow!("boom"), Boundary::GetDef, "//c:t");
        assert_eq!(format!("{a:#}"), format!("{b:#}"), "the same text");
        assert_eq!(deduped(vec![a, b]), 2);
    }

    /// One problem reached by two paths, one wrapper deeper than the other,
    /// is one: a blamed one by its shared cause, a culprit-less one by its
    /// stage and target.
    #[test]
    fn dedupe_merges_one_problem_whose_text_differs() {
        let cause = hcore::hmemoizer::nest(anyhow::anyhow!("boom"));
        let again = hcore::hmemoizer::share(&cause).expect("a nested error is shared");
        let direct = staged(cause, Boundary::GetDef, "//c:t");
        let through = staged(
            staged(again, Boundary::GetDef, "//c:t").context("resolving //a:top's deps"),
            Boundary::GetDef,
            "//a:top",
        );
        assert_ne!(format!("{direct:#}"), format!("{through:#}"));
        let shortest = hcore::hmemoizer::frames(&direct).len();
        let kept = super::dedupe_problems(vec![
            walked(through),
            super::found(
                Check::Gitignore,
                None,
                Some(".gitignore"),
                "a finding".into(),
            ),
            walked(direct),
        ]);
        assert_eq!(kept.len(), 2, "{kept:#?}");
        assert_eq!(
            hcore::hmemoizer::frames(walked_error(&kept[0])).len(),
            shortest,
            "the shorter chain is kept, at the first arrival's place: {:#}",
            walked_error(&kept[0])
        );
        assert_eq!(found_record(&kept[1]).diagnostic.message, "a finding");

        let link = staged(anyhow::anyhow!("no output x"), Boundary::Link, "//p:t");
        let wrapped = staged(
            anyhow::anyhow!("no output x").context("hashing outputs"),
            Boundary::Link,
            "//p:t",
        );
        assert_ne!(format!("{link:#}"), format!("{wrapped:#}"));
        assert_eq!(deduped(vec![link, wrapped]), 1);
    }

    /// A diagnostic of `//c:t`'s at `c/BUILD:1:5`, as its own object.
    fn located() -> anyhow::Error {
        staged(
            anyhow::Error::new(located_diagnostic()),
            Boundary::GetDef,
            "//c:t",
        )
    }

    /// One cause raised twice, as two objects (no memoizer shared it), with
    /// one culprit, type and location, is one problem: the key is the
    /// innermost error's type, not its object.
    #[test]
    fn dedupe_merges_one_known_cause_raised_as_two_objects() {
        assert_eq!(deduped(vec![located(), located()]), 1);

        let missing = |dep: &str| {
            let nf = hplugin::error::TargetNotFoundError {
                addr: parse_addr(dep).expect("addr"),
            };
            staged(anyhow::Error::new(nf), Boundary::GetDef, "//c:t")
        };
        assert_eq!(
            deduped(vec![missing("//b:x"), missing("//b:x")]),
            1,
            "one missing dep, twice"
        );
        assert_eq!(
            deduped(vec![missing("//b:x"), missing("//b:y")]),
            2,
            "two missing deps of one declarer"
        );
    }

    /// Two known types on one culprit and location are two problems.
    #[test]
    fn dedupe_keeps_two_known_types_of_one_culprit_apart() {
        let missing = staged(
            anyhow::Error::new(hplugin::error::TargetNotFoundError {
                addr: parse_addr("//b:x").expect("addr"),
            }),
            Boundary::GetDef,
            "//c:t",
        );
        let driver = staged(
            anyhow::Error::new(hplugin::error::DriverNotFound {
                driver: "nosuch".to_owned(),
                nearest: Vec::new(),
                of_plugin: Vec::new(),
                left_out: None,
            }),
            Boundary::GetDef,
            "//c:t",
        );
        assert_eq!(deduped(vec![missing, driver]), 2);

        // The same location, from a diagnostic on each chain.
        let under = staged(
            anyhow::Error::new(hplugin::error::CycleError::through(
                parse_addr("//c:t").expect("addr"),
            ))
            .context(located_diagnostic()),
            Boundary::GetDef,
            "//c:t",
        );
        assert_eq!(deduped(vec![located(), under]), 2);
    }

    /// A diagnostic at `c/BUILD:1:5`.
    fn located_diagnostic() -> hplugin::diagnostic::Diagnostic {
        use hplugin::diagnostic::{Diagnostic, SourceLoc, Stage};
        let at = SourceLoc::checked("c/BUILD".to_owned(), 1, 5).expect("location");
        Diagnostic::new(Stage::Eval, "boom").with_location(at)
    }

    /// An error of a type the key does not know is keyed on its object:
    /// two objects are two problems, one object reached twice is one.
    #[test]
    fn dedupe_keys_an_unknown_type_on_its_object() {
        #[derive(Debug)]
        struct Unlisted;
        impl std::fmt::Display for Unlisted {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("unlisted")
            }
        }
        impl std::error::Error for Unlisted {}

        let at = |e| staged(e, Boundary::GetDef, "//c:t");
        assert_eq!(
            deduped(vec![
                at(anyhow::Error::new(Unlisted)),
                at(anyhow::Error::new(Unlisted))
            ]),
            2,
            "two objects"
        );
        let cause = hcore::hmemoizer::nest(anyhow::Error::new(Unlisted));
        let again = hcore::hmemoizer::share(&cause).expect("a nested error is shared");
        assert_eq!(deduped(vec![at(cause), at(again)]), 1, "one object");
    }

    /// Two culprit-less errors at another stage, or for another target, are
    /// two problems, whatever their text.
    #[test]
    fn dedupe_keeps_culpritless_errors_of_other_stages_or_targets_apart() {
        let at = |boundary, addr| staged(anyhow::anyhow!("no output x"), boundary, addr);
        assert_eq!(
            deduped(vec![
                at(Boundary::Link, "//p:a"),
                at(Boundary::Link, "//p:b")
            ]),
            2,
            "another target"
        );
        assert_eq!(
            deduped(vec![
                at(Boundary::Link, "//p:a"),
                at(Boundary::Meta, "//p:a")
            ]),
            2,
            "another stage"
        );
    }

    /// A walked problem is the first arrival's check, at its place, with
    /// the target and error of the arrival kept (the shortest chain).
    #[test]
    fn dedupe_keeps_the_first_check_and_the_kept_arrivals_target() {
        let cause = hcore::hmemoizer::nest(anyhow::anyhow!("boom"));
        let again = hcore::hmemoizer::share(&cause).expect("a nested error is shared");
        let direct = staged(cause, Boundary::GetDef, "//c:t");
        let through = staged(
            staged(again, Boundary::GetDef, "//c:t"),
            Boundary::GetDef,
            "//a:top",
        );
        let kept = super::dedupe_problems(vec![
            Problem::Walked(Walked {
                check: Check::Link,
                at: Some(parse_addr("//a:top").expect("addr")),
                error: through,
            }),
            Problem::Walked(Walked {
                check: Check::CodegenOverlap,
                at: None,
                error: direct,
            }),
        ]);
        let [Problem::Walked(w)] = kept.as_slice() else {
            panic!("one problem: {kept:#?}");
        };
        assert_eq!(w.check, Check::Link, "the first arrival's check");
        assert_eq!(w.at, None, "the kept arrival's target");
        assert_eq!(hcore::hmemoizer::frames(&w.error).len(), 2);
    }

    /// One file that did not evaluate, reached by the link walk through a
    /// target and by a package scan through none, is one problem. The arrival
    /// kept is the one entered through a target, whichever came first and
    /// however much shorter the scan's chain is. Only that arrival draws how
    /// the request reached the file ("evaluated while looking up …"). The e2e
    /// test `validate::validate_box_is_runs_box_less_its_took_down_row` checks
    /// the box.
    #[test]
    fn dedupe_keeps_the_arrival_entered_through_a_target() {
        use hplugin::diagnostic::{Diagnostic, SourceLoc, Stage};
        let at = SourceLoc::checked("b/BUILD".to_owned(), 1, 5).expect("location");
        let cause = hcore::hmemoizer::nest(
            anyhow::Error::new(Diagnostic::new(Stage::Eval, "boom").with_location(at)).context(
                hplugin::error::FileEvalFailed {
                    file: "b/BUILD".into(),
                },
            ),
        );
        let top = parse_addr("//a:top").expect("addr");
        let arrivals = || {
            let again = hcore::hmemoizer::share(&cause).expect("a nested error is shared");
            let looked_up = Problem::Walked(Walked {
                check: Check::Link,
                at: Some(top.clone()),
                error: staged(
                    staged(again, Boundary::GetSpec, "//b:missing"),
                    Boundary::Link,
                    "//a:top",
                ),
            });
            let scanned = Problem::Walked(Walked {
                check: Check::Gitignore,
                at: None,
                error: hcore::hmemoizer::share(&cause).expect("a nested error is shared"),
            });
            (looked_up, scanned)
        };
        let (looked_up, scanned) = arrivals();
        let (again_looked_up, again_scanned) = arrivals();
        for (order, problems, first) in [
            ("looked up first", vec![looked_up, scanned], Check::Link),
            (
                "scanned first",
                vec![again_scanned, again_looked_up],
                Check::Gitignore,
            ),
        ] {
            let kept = super::dedupe_problems(problems);
            let [Problem::Walked(w)] = kept.as_slice() else {
                panic!("{order}: one problem: {kept:#?}");
            };
            assert_eq!(w.check, first, "{order}: the first arrival's check");
            assert_eq!(w.at.as_ref(), Some(&top), "{order}: the looked-up arrival");
        }
    }

    /// A walk's aggregate failure is one problem per member, never one
    /// problem holding them all.
    #[test]
    fn a_walks_aggregate_is_one_problem_per_member() {
        let agg = MultiError(vec![
            anyhow::anyhow!("target a failed"),
            anyhow::anyhow!("target b failed"),
        ]);
        let problems = super::walked(Check::ListedFacts, agg.into());
        assert_eq!(problems.len(), 2, "{problems:#?}");
        for p in &problems {
            assert!(
                matches!(p, Problem::Walked(w) if w.check == Check::ListedFacts && w.at.is_none()),
                "{p:?}"
            );
        }
    }

    /// `heph validate`'s text: each problem's box, as `heph run` draws a
    /// failure's, then the count.
    #[test]
    fn validation_failed_draws_a_box_per_problem_then_the_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rel = WorkspaceRel::workspace(dir.path());
        let shown = |addr: &str, message: &str| Shown {
            check: Check::ListedFacts,
            stage: None,
            what: What::Record(Box::new(super::finding(
                Some(&parse_addr(addr).expect("addr")),
                None,
                message.to_owned(),
            ))),
        };
        let one = ValidationFailed {
            problems: vec![shown("//p:a", "first")],
            root: dir.path().to_path_buf(),
        };
        assert_eq!(
            one.render(false, &rel),
            "✗ //p:a\n  first\n\nerror: validation failed: 1 problem\n"
        );
        let two = ValidationFailed {
            problems: vec![shown("//p:a", "first"), shown("//p:b", "second")],
            root: dir.path().to_path_buf(),
        };
        assert_eq!(
            two.render(false, &rel),
            "✗ //p:a\n  first\n\n✗ //p:b\n  second\n\nerror: validation failed: 2 problems\n"
        );
    }

    fn item(kind: ItemKind, path: &str) -> StatusItem {
        StatusItem {
            kind,
            path: Some(path.to_string()),
            addr: Some("//p:gen".to_string()),
            output: None,
            fix: "heph tool codegen gitignore".to_string(),
            detail: format!("detail of {path}"),
            package: None,
            error: None,
        }
    }

    #[test]
    fn local_findings_skip_the_stale_section_and_point_at_status() {
        // The link check reports an unresolved target, so it is not here.
        let report = StatusReport {
            check: false,
            items: vec![
                item(ItemKind::SectionStale, ".gitignore"),
                item(ItemKind::NoLongerGenerated, "p/a.go"),
                item(ItemKind::Unresolved, "//r:t"),
                item(ItemKind::ForeignLine, "/q/b.go"),
            ],
            hint: None,
        };
        let w = local_findings_warnings(&report);
        assert_eq!(w.len(), 3, "two items and the pointer: {w:?}");
        assert!(w[0].contains("p/a.go") && w[0].contains("no_longer_generated"));
        assert!(w[1].contains("/q/b.go") && w[1].contains("foreign_line"));
        assert!(w[2].contains("2 generated file findings"), "{w:?}");
        assert!(w[2].ends_with("run heph tool codegen status"), "{w:?}");
        assert!(w.iter().all(|l| l.starts_with("warning: ")));
        assert!(!w.iter().any(|l| l.contains(".gitignore")), "{w:?}");

        let clean = StatusReport {
            items: vec![item(ItemKind::SectionStale, ".gitignore")],
            ..StatusReport::default()
        };
        assert!(local_findings_warnings(&clean).is_empty());
    }

    /// `--json` has one object per problem. A finding has the facts of its
    /// record and a null stage. An error no target is blamed for has its
    /// frames on one line and nothing else.
    #[test]
    fn json_view_lists_every_problem_as_an_object() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let rel = WorkspaceRel::workspace(dir.path());
        let problems = [
            Shown {
                check: Check::Gitignore,
                stage: None,
                what: What::Record(Box::new(super::finding(
                    None,
                    Some(".gitignore"),
                    "stale\nsection".to_owned(),
                ))),
            },
            Shown {
                check: Check::CodegenOverlap,
                stage: None,
                what: What::Error(anyhow::anyhow!("inner").context("outer")),
            },
        ];
        let view = ValidateView::new(&problems, vec!["warning: w".to_string()], &rel);
        assert_eq!(view.warnings, ["warning: w"]);
        let json = serde_json::to_value(&view)?;
        assert_eq!(
            json["problems"],
            serde_json::json!([
                {
                    "check": "gitignore", "addr": null, "file": ".gitignore",
                    "error": "stale section", "stage": null, "location": null,
                    "hints": [], "causes": [], "truncated": false, "boundary": null,
                },
                {
                    "check": "codegen_overlap", "addr": null, "file": null,
                    "error": "outer: inner", "stage": null, "location": null,
                    "hints": [], "causes": [], "truncated": false, "boundary": null,
                },
            ])
        );
        assert!(ValidateView::new(&[], Vec::new(), &rel).problems.is_empty());
        output::check_keys(&view)
    }

    // ---- shadowed check targets --------------------------------------------

    use super::shadowed_check_problems;
    use crate::engine::{Config, Discovery, Engine, PluginParts};
    use crate::htmatcher::Matcher;
    use crate::htpkg::PkgBuf;
    use crate::pluginbuildfile::ShadowedChecks;
    use futures::TryStreamExt;
    use hcore::htvalue::Value;
    use hcore::htvalue::signature::{FnSignature, Param, ParamType};
    use hplugin::function::{
        DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef,
    };
    use std::sync::Arc;

    /// `heph.codegen.rule(name = …)`: declares an `exec` target named `name`.
    struct RuleFn;

    #[async_trait::async_trait]
    impl PluginFn for RuleFn {
        async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
            let Some(Value::String(name)) = args.named.get("name") else {
                anyhow::bail!("rule: `name` must be a string");
            };
            let mut outcome = FnOutcome::from(Value::String(format!("//{}:{name}", ctx.pkg)));
            outcome.declare_target(DeclaredTarget {
                name: name.clone(),
                driver: "exec".to_string(),
                ..Default::default()
            });
            Ok(outcome)
        }
    }

    /// The files under `root`, an engine over them with the buildfile plugin
    /// built by the binary's own factory and a declaring `heph.codegen.rule`,
    /// and the shadow record that factory was given.
    fn shadow_ws(files: &[(&str, &str)]) -> (tempfile::TempDir, Arc<Engine>, ShadowedChecks) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, content) in files {
            let abs = dir.path().join(path);
            std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
            std::fs::write(&abs, content).expect("write");
        }
        let (e, shadowed) = shadow_engine(dir.path(), &[]);
        (dir, e, shadowed)
    }

    /// The engine [`shadow_ws`] builds over `root`, with `plugins` applied
    /// after `buildfile` the way a run applies them.
    pub(crate) fn shadow_engine(
        root: &std::path::Path,
        plugins: &[crate::engine::config_yaml::PluginSpec],
    ) -> (Arc<Engine>, ShadowedChecks) {
        let mut e = Engine::new(Config::for_tests(root.to_path_buf())).expect("engine");
        let shadowed = ShadowedChecks::default();
        crate::commands::bootstrap::register_builtin_factories_with(&mut e, root, shadowed.clone())
            .expect("factories");
        e.register_plugin("codegen", |_| {
            Ok(PluginParts::default().with_functions(vec![PluginFnDef {
                name: "rule".to_string(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![Param::required("name", ParamType::String)],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: "Declare an exec target.".to_string(),
                func: Arc::new(RuleFn),
            }]))
        })
        .expect("codegen plugin");
        let mut specs: Vec<crate::engine::config_yaml::PluginSpec> =
            serde_yaml::from_str::<crate::engine::config_yaml::ConfigYaml>(
                "plugins: [{builtin: buildfile}]",
            )
            .expect("buildfile spec")
            .plugins;
        specs.extend_from_slice(plugins);
        e.register_plugins_with(&specs, &crate::commands::bootstrap::test_host::load(root))
            .expect("apply plugins");
        (Arc::new(e), shadowed)
    }

    /// Run validate's link walk over `matcher` (which lists every package in
    /// scope), then its shadow check.
    async fn shadow_problems(
        engine: &Arc<Engine>,
        shadowed: &ShadowedChecks,
        matcher: &Matcher,
    ) -> Vec<Seen> {
        let _: Vec<_> = Arc::clone(engine)
            .query(engine.new_state(), matcher, Discovery::Complete)
            .try_collect()
            .await
            .expect("query");
        shadowed_check_problems(shadowed, matcher)
            .iter()
            .map(|p| {
                assert!(
                    matches!(p, Problem::Found(Check::ShadowedCheck, _)),
                    "{p:?}"
                );
                Seen::of(found_record(p))
            })
            .collect()
    }

    /// What a shadow's box shows: its target, where it was declared (the
    /// typed location, as `file:line:col`), and its message.
    #[derive(Debug, PartialEq)]
    struct Seen {
        addr: String,
        at: Option<String>,
        message: String,
    }

    impl Seen {
        fn of(rec: &FailureRecord) -> Self {
            Self {
                addr: rec.addr.clone().unwrap_or_default(),
                at: rec.diagnostic.location.as_ref().map(ToString::to_string),
                message: rec.diagnostic.message.clone(),
            }
        }

        fn new(addr: &str, at: &str, message: String) -> Self {
            Self {
                addr: addr.to_owned(),
                at: Some(at.to_owned()),
                message,
            }
        }
    }

    /// A shadow's message for `check`.
    fn shadows(check: &str) -> String {
        format!("shadows the BUILD-file check `{check}`: {FIX}")
    }

    const FIX: &str = "rename the target, or remove it to get the check back";

    /// An unknown reference in a `bash` target fails `heph validate`, and the
    /// same text in an `exec` target does not.
    #[tokio::test]
    async fn validate_reports_an_unknown_reference() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("p")).expect("mkdir");
        for (path, content) in [
            (
                ".hephconfig",
                "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n\
                 telemetry:\n  enabled: false\n",
            ),
            (
                "p/BUILD",
                "target(name = \"typo\", driver = \"bash\", run = \"echo ${raed://p:v}\")\n\
                 target(name = \"text\", driver = \"exec\", run = [\"echo\", \"${raed://p:v}\"])\n",
            ),
        ] {
            std::fs::write(dir.path().join(path), content).expect("write");
        }
        let found = super::validate_workspace_at(dir.path())
            .await
            .expect("validate's checks ran");
        let text = found.text.expect("a problem");
        assert!(
            text.contains("//p:typo: `run` has `${raed://p:v}`, which is no reference that"),
            "{text}"
        );
        assert!(!text.contains("//p:text"), "{text}");
    }

    /// The engine that `heph validate` builds hands validate the same record
    /// that the buildfile provider writes to, and validate's own check sequence
    /// turns a shadow into its failure.
    #[tokio::test]
    async fn validate_engine_reports_shadow() {
        use crate::engine::gitignore::{BEGIN_MARKER, END_MARKER};
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, content) in [
            (
                ".hephconfig",
                "plugins:\n  - builtin: buildfile\ntelemetry:\n  enabled: false\n",
            ),
            (
                "pkg/BUILD",
                "target(name = \"build-format\", driver = \"textfile\", text = \"mine\")\n",
            ),
            (
                "clean/BUILD",
                "target(name = \"t\", driver = \"textfile\", text = \"x\")\n",
            ),
        ] {
            let abs = dir.path().join(path);
            std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
            std::fs::write(&abs, content).expect("write");
        }
        // An up-to-date section, so the shadow is the only problem.
        std::fs::write(
            dir.path().join(".gitignore"),
            format!("{BEGIN_MARKER}\n{END_MARKER}\n"),
        )
        .expect("write .gitignore");
        let (engine, _shutdown, shadowed) = crate::commands::bootstrap::new_validate_engine_at(
            dir.path(),
            &crate::commands::GlobalOptions::default(),
            None,
        )
        .expect("validate engine");
        let validate = super::Validate {
            engine: Arc::clone(&engine),
            matcher: Matcher::PackagePrefix(PkgBuf::from("")),
            scoped: false,
            root: dir.path().to_path_buf(),
            shadowed,
        };
        let gaps = crate::engine::Gaps::new("//...".to_string());
        let shown = validate
            .check(
                &engine.new_state(),
                Discovery::keep_going_unless(false, &gaps),
                &|_| {},
            )
            .await
            .expect("validate's checks ran");
        let seen: Vec<_> = shown
            .iter()
            .map(|s| match &s.what {
                What::Record(rec) if s.check == Check::ShadowedCheck => Seen::of(rec),
                _ => panic!("only the shadow fails validate: {s:?}"),
            })
            .collect();
        assert_eq!(
            seen,
            [Seen::new(
                "//pkg:build-format",
                "pkg/BUILD:1:1",
                shadows("build-format")
            )]
        );
    }

    #[tokio::test]
    async fn shadowed_check_target_fails() {
        let (_dir, engine, shadowed) = shadow_ws(&[
            (
                "pkg/BUILD",
                "target(name = \"t\", driver = \"exec\")\n\
                 target(name = \"build-lint-check\", driver = \"exec\")\n",
            ),
            (
                "other/BUILD",
                "target(name = \"build-format\", driver = \"exec\")\n",
            ),
            ("clean/BUILD", "target(name = \"t\", driver = \"exec\")\n"),
        ]);
        let all = Matcher::PackagePrefix(PkgBuf::from(""));
        let problems = shadow_problems(&engine, &shadowed, &all).await;
        assert_eq!(
            problems,
            [
                Seen::new(
                    "//other:build-format",
                    "other/BUILD:1:1",
                    shadows("build-format")
                ),
                Seen::new(
                    "//pkg:build-lint-check",
                    "pkg/BUILD:2:1",
                    shadows("build-lint-check")
                ),
            ]
        );

        // A scoped validate reports only its own scope.
        let scoped = Matcher::PackagePrefix(PkgBuf::from("pkg"));
        assert_eq!(
            shadow_problems(&engine, &shadowed, &scoped).await.len(),
            1,
            "only //pkg's conflict is in scope"
        );
    }

    #[tokio::test]
    async fn shadow_from_function_and_loaded_file() {
        let (_dir, engine, shadowed) = shadow_ws(&[
            (
                "pkg/BUILD",
                "load(\"//lib/defs.star\", \"mk\")\n\
                 heph.codegen.rule(name = \"build-format\")\n\
                 mk()\n",
            ),
            (
                "lib/defs.star",
                "def mk():\n    target(name = \"build-format-check\", driver = \"exec\")\n",
            ),
        ]);
        let all = Matcher::PackagePrefix(PkgBuf::from(""));
        assert_eq!(
            shadow_problems(&engine, &shadowed, &all).await,
            [
                Seen::new(
                    "//pkg:build-format",
                    "pkg/BUILD:2:1",
                    shadows("build-format")
                ),
                Seen::new(
                    "//pkg:build-format-check",
                    "lib/defs.star:2:5",
                    format!(
                        "shadows the BUILD-file check `build-format-check` (called from \
                         pkg/BUILD:3:1): {FIX}"
                    )
                ),
            ]
        );
    }
}
