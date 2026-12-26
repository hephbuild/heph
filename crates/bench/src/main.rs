mod codegen;
mod compare;
mod dist;
mod inprocess;
mod timing;

use anyhow::{Context, Result};
use bench_corpus::CorpusParams;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};
use std::process::Command;
use timing::{RunResults, ScenarioResult};

/// Perf-regression harness: generate a deterministic synthetic corpus, time
/// `heph` scenarios against it (in-process or the real prebuilt binary +
/// plugin cdylib), and decide baseline-vs-candidate regression.
#[derive(Parser)]
#[command(name = "heph-bench")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate a synthetic corpus.
    Corpus(GenerateArgs),
    /// Orchestrate a scenario across both candidate and baseline, in-process
    /// (Tier A) or against real binaries (Tier B).
    Run {
        #[command(subcommand)]
        cmd: RunCmd,
    },
    /// Tier A's minimal, stable "subject" primitive — see its own doc
    /// comment. Not meant to be run by hand; `run inprocess` spawns it.
    MeasureInprocess(MeasureInprocessArgs),
    /// Decide regression between two `run` result files.
    Compare(CompareArgs),
    /// The codegen index's exact bars on a codegen corpus, on this build's
    /// own engine (no baseline): a warm build commits nothing and takes no
    /// lock, a publish copies only its own rows, and `status` on a miss
    /// stays flat as the section grows. Exits non-zero when one fails.
    CheckCodegen(CheckCodegenArgs),
}

#[derive(Args)]
struct GenerateArgs {
    #[arg(long, default_value_t = 0)]
    seed: u64,
    #[arg(long, default_value_t = 1000)]
    targets: usize,
    #[arg(long, default_value_t = 100)]
    packages: usize,
    #[arg(long, default_value_t = 6)]
    layers: usize,
    #[arg(long, default_value_t = 3)]
    fan_out: usize,
    /// 0 = no go/ subtree (Tier B scenarios need this > 0).
    #[arg(long, default_value_t = 0)]
    go_packages: usize,
    #[arg(long, default_value_t = 4)]
    go_max_depth: usize,
    /// Codegen mode: this many `copy` output files spread over `--packages`,
    /// plus a root `.gitignore` managed section. 0 = off.
    #[arg(long, default_value_t = 0)]
    codegen_files: usize,
    /// The `tools/gorepogen` directory `--go-packages` runs. Defaults to the
    /// one in the checkout this binary was built from, so a binary that runs
    /// on another machine must be given it.
    #[arg(long)]
    gorepogen_dir: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Clone, Copy, ValueEnum)]
enum MeasureMode {
    /// Get the corpus into the state a measured rep expects (wipe + one
    /// throwaway build). Prints nothing.
    Prepare,
    /// One measured rep. Prints ONLY the elapsed milliseconds, as a single
    /// line — the entire contract a caller can rely on.
    Once,
}

#[derive(Args)]
struct MeasureInprocessArgs {
    #[arg(long)]
    corpus: PathBuf,
    #[arg(long, value_enum)]
    scenario: inprocess::Scenario,
    #[arg(long, value_enum)]
    mode: MeasureMode,
}

#[derive(Subcommand)]
enum RunCmd {
    Inprocess(RunInprocessArgs),
    Dist(RunDistArgs),
}

/// Why this orchestrates both sides in one call instead of being invoked
/// once per side: the engine under test is compiled into the `heph-bench`
/// binary itself for Tier A, so candidate and baseline are two different
/// compiled artifacts — there is no single binary that can link both
/// engines to compare them in-process. Baseline's binary is always fetched
/// from a past release, so it is compiled from OLDER source than whatever
/// orchestration logic (warmup counts, rep counts, interleaving order,
/// output format) the current PR wants — asking baseline's binary to
/// understand new orchestration flags means every such change needs a
/// bootstrap PR before it can be exercised (this crate hit that twice).
///
/// The fix: shrink what a per-commit binary needs to expose to the smallest
/// possible stable contract — `measure-inprocess --mode prepare|once`,
/// which prints only a single elapsed-ms number and needs no format changes
/// to support new orchestration ideas — and keep ALL orchestration in the
/// current checkout's own `heph-bench`, spawned fresh for every run. This
/// command spawns that primitive on `--candidate-bin` AND `--baseline-bin`
/// symmetrically (never calling in-process on itself, even though it could
/// for the candidate side) so both sides pay identical process-spawn
/// overhead — that overhead is then symmetric noise on both sides of every
/// rep, not a fixed advantage for whichever side skips it.
#[derive(Args)]
struct RunInprocessArgs {
    #[arg(long)]
    candidate_bin: PathBuf,
    #[arg(long)]
    baseline_bin: PathBuf,
    #[arg(long)]
    corpus: PathBuf,
    #[arg(long, value_enum)]
    scenario: inprocess::Scenario,
    #[arg(long, default_value_t = 1)]
    warmup: usize,
    #[arg(long, default_value_t = 5)]
    reps: usize,
    #[arg(long)]
    out_candidate: PathBuf,
    #[arg(long)]
    out_baseline: PathBuf,
}

/// Unlike Tier A, `heph`/the go plugin are already prebuilt artifacts on
/// both sides and the code driving them (`dist::prepare`/`measure_once`) is
/// always the current checkout's own — there is no per-commit "subject"
/// binary to keep compatible here, so this calls into that module directly
/// rather than spawning anything. Still orchestrates both sides in one
/// command, interleaved, for the same symmetric-noise reasoning as
/// `RunInprocessArgs` — and for a uniform shape between the two tiers.
#[derive(Args)]
struct RunDistArgs {
    /// Directory containing the prebuilt `heph` binary and plugin cdylibs
    /// (same layout `crates/bin-e2e`'s `Dist` expects). Never rebuilt here.
    #[arg(long)]
    candidate_dist: PathBuf,
    #[arg(long)]
    baseline_dist: PathBuf,
    #[arg(long)]
    corpus: PathBuf,
    #[arg(long, value_enum)]
    scenario: dist::Scenario,
    #[arg(long, default_value_t = 1)]
    warmup: usize,
    #[arg(long, default_value_t = 3)]
    reps: usize,
    #[arg(long)]
    out_candidate: PathBuf,
    #[arg(long)]
    out_baseline: PathBuf,
}

#[derive(Args)]
struct CheckCodegenArgs {
    /// A codegen corpus (`corpus --codegen-files N`, N >= 2 packages' worth).
    /// Its heph home is wiped; every BUILD file edited is restored.
    #[arg(long)]
    corpus: PathBuf,
    /// `status` calls per microbench sample.
    #[arg(long, default_value_t = 200_000)]
    status_iters: usize,
    /// Interleaved microbench rounds; the bar is on the medians.
    #[arg(long, default_value_t = 5)]
    status_rounds: usize,
}

#[derive(Args)]
struct CompareArgs {
    #[arg(long)]
    baseline: PathBuf,
    #[arg(long)]
    candidate: PathBuf,
    /// JSON map of scenario -> threshold pct, e.g. `{"scale": 12.0}`.
    /// Scenarios not listed use `--default-threshold-pct`.
    #[arg(long)]
    thresholds: Option<PathBuf>,
    #[arg(long, default_value_t = 8.0)]
    default_threshold_pct: f64,
    /// Regression must clear `noise_k` baseline standard deviations, not
    /// just the pct threshold.
    #[arg(long, default_value_t = 2.0)]
    noise_k: f64,
    #[arg(long)]
    out: Option<PathBuf>,
    /// Write the per-scenario verdicts as JSON — machine-readable numbers
    /// (mean_ms, delta_pct, threshold_pct, regression) for a caller that
    /// wants to push them somewhere (a metrics backend, a dashboard) rather
    /// than parse the markdown table.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Print the verdict but always exit 0 — the local escape hatch. In CI
    /// the equivalent is the repo admin's existing bypass on required
    /// checks, not a flag baked into the job.
    #[arg(long)]
    allow_regression: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Corpus(args) => run_corpus(args),
        Cmd::Run { cmd } => run_run(cmd),
        Cmd::MeasureInprocess(args) => block_on(run_measure_inprocess(args)),
        Cmd::Compare(args) => run_compare(args),
        Cmd::CheckCodegen(args) => block_on(run_check_codegen(args)),
    }
}

/// Drive `f` to completion on a fresh multi-threaded runtime — for the
/// commands that run the engine in-process. The `run` orchestrators only
/// spawn and wait, so they get none.
fn block_on(f: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?
        .block_on(f)
}

async fn run_check_codegen(args: CheckCodegenArgs) -> Result<()> {
    let corpus = args
        .corpus
        .canonicalize()
        .with_context(|| format!("canonicalize {}", args.corpus.display()))?;
    let manifest = bench_corpus::load_manifest(&corpus)
        .context("load corpus manifest (run `corpus --codegen-files N` first)")?;
    let checks = codegen::check(&corpus, &manifest, args.status_iters, args.status_rounds).await?;
    let mut failed = 0;
    for c in &checks {
        let verdict = if c.ok { "ok" } else { "FAIL" };
        println!("{verdict} {}: {}", c.name, c.detail);
        failed += usize::from(!c.ok);
    }
    if failed > 0 {
        anyhow::bail!("{failed} codegen check(s) failed — see above");
    }
    Ok(())
}

fn run_corpus(args: GenerateArgs) -> Result<()> {
    std::fs::create_dir_all(&args.out).with_context(|| format!("create {}", args.out.display()))?;
    let params = CorpusParams {
        seed: args.seed,
        target_count: args.targets,
        packages: args.packages,
        layers: args.layers,
        fan_out: args.fan_out,
        go_packages: args.go_packages,
        go_max_depth: args.go_max_depth,
        codegen_files: args.codegen_files,
        gorepogen_dir: args
            .gorepogen_dir
            .unwrap_or_else(bench_corpus::default_gorepogen_dir),
    };
    let manifest = bench_corpus::generate(&params, &args.out).context("generate corpus")?;
    println!(
        "generated {} bash targets across {} packages, {} go packages, at {}",
        manifest.bash_addrs.len(),
        manifest.bash_packages.len(),
        manifest.go_package_count,
        args.out.display()
    );
    Ok(())
}

async fn run_measure_inprocess(args: MeasureInprocessArgs) -> Result<()> {
    match args.mode {
        MeasureMode::Prepare => {
            inprocess::prepare(&args.corpus, args.scenario)
                .await
                .context("prepare inprocess scenario")?;
        }
        MeasureMode::Once => {
            let ms = inprocess::measure_once(&args.corpus, args.scenario)
                .await
                .context("measure inprocess scenario")?;
            println!("{ms}");
        }
    }
    Ok(())
}

/// Spawns `bin measure-inprocess ...` against `bin`'s own heph home and, for
/// `Once`, parses its one line of stdout as the elapsed milliseconds. `corpus` must already be
/// absolute — this never changes the child's cwd, but staying consistent
/// with the rest of this crate's (hard-won) path handling avoids relying on
/// that.
fn spawn_measure_inprocess(
    bin: &Path,
    corpus: &Path,
    scenario: inprocess::Scenario,
    mode: MeasureMode,
) -> Result<Option<f64>> {
    inprocess::write_inprocess_config(corpus, bin)?;
    let mode_str = match mode {
        MeasureMode::Prepare => "prepare",
        MeasureMode::Once => "once",
    };
    let out = Command::new(bin)
        .arg("measure-inprocess")
        .arg("--corpus")
        .arg(corpus)
        .args(["--scenario", scenario.subject().name(), "--mode", mode_str])
        .output()
        .with_context(|| format!("spawn {} measure-inprocess", bin.display()))?;
    if !out.status.success() {
        anyhow::bail!(
            "{} measure-inprocess failed: status {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            bin.display(),
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
    match mode {
        MeasureMode::Prepare => Ok(None),
        MeasureMode::Once => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let ms: f64 = stdout.trim().parse().with_context(|| {
                format!(
                    "parse elapsed ms from {} measure-inprocess: {stdout:?}",
                    bin.display()
                )
            })?;
            Ok(Some(ms))
        }
    }
}

fn run_run(cmd: RunCmd) -> Result<()> {
    match cmd {
        RunCmd::Inprocess(args) => run_inprocess_both(args),
        RunCmd::Dist(args) => run_dist_both(args),
    }
}

/// One side of a baseline-vs-candidate comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Candidate,
    Baseline,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Candidate => "candidate",
            Side::Baseline => "baseline",
        }
    }

    /// `candidate` or `baseline`, whichever this side is.
    fn pick<T>(self, candidate: T, baseline: T) -> T {
        match self {
            Side::Candidate => candidate,
            Side::Baseline => baseline,
        }
    }
}

/// Runs `warmup` prepare rounds, then interleaves `reps` measured rounds
/// (candidate, baseline, candidate, baseline, ...) so a systematic drift on
/// the runner — thermal state ramping up, a noisy neighbor arriving
/// mid-job — lands on both sides symmetrically instead of biasing whichever
/// side happens to run its whole batch second. Round `i` starts with one
/// `mutate(i)`, before either side: each side has its own cache, so an edit
/// per side would have the candidate rebuild two edits and the baseline one.
/// With `settle`, one round is measured, printed and dropped before the
/// counted ones. The baseline is prepared last, so without it only the
/// candidate's first rep comes right after a long build by the other binary,
/// and pays for whatever the OS dropped about its files meanwhile (macOS
/// checks a binary it does not remember: ~500ms, against ~10ms afterwards).
/// Returns the (candidate, baseline) timings, in rep order.
fn interleave(
    warmup: usize,
    settle: bool,
    reps: usize,
    mut prepare: impl FnMut(Side) -> Result<()>,
    mut mutate: impl FnMut(u64) -> Result<()>,
    mut measure: impl FnMut(Side) -> Result<f64>,
) -> Result<(Vec<f64>, Vec<f64>)> {
    for _ in 0..warmup {
        prepare(Side::Candidate)?;
        prepare(Side::Baseline)?;
    }
    if settle {
        let candidate = measure(Side::Candidate)?;
        let baseline = measure(Side::Baseline)?;
        println!("settling, not counted: candidate {candidate:.1}ms, baseline {baseline:.1}ms");
    }

    let mut candidate_ms = Vec::with_capacity(reps);
    let mut baseline_ms = Vec::with_capacity(reps);
    for i in 0..reps {
        mutate(i as u64)?;
        candidate_ms.push(measure(Side::Candidate)?);
        baseline_ms.push(measure(Side::Baseline)?);
    }
    Ok((candidate_ms, baseline_ms))
}

/// [`interleave`]s spawns of each side's `measure-inprocess`. `blocking
/// spawn` per rep is deliberate: there is nothing to overlap (the whole
/// point is serialized, alternating timing), so async buys nothing here.
fn run_inprocess_both(args: RunInprocessArgs) -> Result<()> {
    let corpus = args
        .corpus
        .canonicalize()
        .with_context(|| format!("canonicalize {}", args.corpus.display()))?;
    let manifest = bench_corpus::load_manifest(&corpus)
        .context("load corpus manifest (run `corpus` first)")?;

    let (candidate_ms, baseline_ms) = interleave(
        args.warmup,
        // Timed inside the spawned process: its launch is not in the numbers.
        false,
        args.reps,
        |side| {
            spawn_measure_inprocess(
                side.pick(&args.candidate_bin, &args.baseline_bin),
                &corpus,
                args.scenario,
                MeasureMode::Prepare,
            )
            .with_context(|| format!("prepare {}", side.name()))?;
            Ok(())
        },
        |seed| inprocess::mutate(&corpus, &manifest, args.scenario, seed),
        |side| {
            spawn_measure_inprocess(
                side.pick(&args.candidate_bin, &args.baseline_bin),
                &corpus,
                args.scenario,
                MeasureMode::Once,
            )
            .with_context(|| format!("measure {}", side.name()))?
            .with_context(|| format!("{} measure-inprocess printed no timing", side.name()))
        },
    )?;

    write_results(
        &args.out_candidate,
        "inprocess",
        args.scenario.name(),
        candidate_ms,
    )?;
    write_results(
        &args.out_baseline,
        "inprocess",
        args.scenario.name(),
        baseline_ms,
    )?;
    Ok(())
}

/// The same [`interleave`] as `run_inprocess_both`, calling straight into
/// `dist::prepare`/`measure_once` (no subprocess spawn of `heph-bench`
/// itself needed — see `RunDistArgs`'s doc comment for why).
fn run_dist_both(args: RunDistArgs) -> Result<()> {
    let corpus = args
        .corpus
        .canonicalize()
        .with_context(|| format!("canonicalize {}", args.corpus.display()))?;
    let manifest = bench_corpus::load_manifest(&corpus)
        .context("load corpus manifest (run `corpus` first)")?;
    let candidate = dist::Dist::locate(&args.candidate_dist).context("locate candidate dist")?;
    let baseline = dist::Dist::locate(&args.baseline_dist).context("locate baseline dist")?;

    let (candidate_ms, baseline_ms) = interleave(
        args.warmup,
        // A cold rep is a whole build: a launch is lost in it, and one more
        // round would cost two of them.
        !matches!(args.scenario, dist::Scenario::Cold),
        args.reps,
        |side| {
            dist::prepare(
                side.pick(&candidate, &baseline),
                &corpus,
                &manifest,
                args.scenario,
            )
            .with_context(|| format!("prepare {}", side.name()))
        },
        |seed| dist::mutate(&corpus, args.scenario, seed),
        |side| {
            if side == Side::Candidate && args.scenario.times_index_lookups() {
                dist::check_populated_index(&candidate, &corpus, &manifest)
                    .context("the candidate's codegen index before its rep")?;
            }
            dist::measure_once(
                side.pick(&candidate, &baseline),
                &corpus,
                &manifest,
                args.scenario,
            )
            .with_context(|| format!("measure {}", side.name()))
        },
    )?;

    write_results(
        &args.out_candidate,
        "dist",
        args.scenario.name(),
        candidate_ms,
    )?;
    write_results(
        &args.out_baseline,
        "dist",
        args.scenario.name(),
        baseline_ms,
    )?;
    Ok(())
}

fn write_results(out: &Path, tier: &str, scenario: &str, wall_ms: Vec<f64>) -> Result<()> {
    let mean = compare::mean(&wall_ms);
    // Every rep, not only the mean: one slow rep and a uniform slowdown have
    // the same mean and different causes.
    println!(
        "{scenario}: {} reps, {mean:.1}ms mean {wall_ms:.0?}",
        wall_ms.len()
    );
    let results = RunResults {
        tier: tier.to_string(),
        scenarios: vec![ScenarioResult {
            scenario: scenario.to_string(),
            wall_ms,
        }],
    };
    let bytes = serde_json::to_vec_pretty(&results).context("encode results")?;
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))
}

fn run_compare(args: CompareArgs) -> Result<()> {
    let baseline = compare::load(&args.baseline).context("load baseline results")?;
    let candidate = compare::load(&args.candidate).context("load candidate results")?;
    let thresholds =
        compare::load_thresholds(args.thresholds.as_deref()).context("load thresholds")?;

    let verdicts = compare::verdicts(
        &baseline,
        &candidate,
        &thresholds,
        args.default_threshold_pct,
        args.noise_k,
    );
    let report = compare::render_markdown(&verdicts);
    print!("{report}");
    if let Some(out) = &args.out {
        std::fs::write(out, &report).with_context(|| format!("write {}", out.display()))?;
    }
    if let Some(json) = &args.json {
        let bytes = serde_json::to_vec_pretty(&verdicts).context("encode verdicts")?;
        std::fs::write(json, bytes).with_context(|| format!("write {}", json.display()))?;
    }

    let any_regression = verdicts.iter().any(|v| v.regression);
    if any_regression && !args.allow_regression {
        anyhow::bail!("regression detected — see table above");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Side, interleave};
    use std::cell::RefCell;

    #[derive(Debug, PartialEq)]
    enum Call {
        Prepare(Side),
        Mutate(u64),
        Measure(Side),
    }

    /// Every warmup prepares candidate then baseline, and every round edits
    /// the sources once, with its index as seed, then measures candidate then
    /// baseline: the alternation that keeps a drifting runner from biasing
    /// one side, and one edit so neither rebuilds more than the other.
    #[test]
    fn interleave_alternates_sides_in_order() {
        let calls = RefCell::new(Vec::new());
        let (candidate, baseline) = interleave(
            2,
            false,
            3,
            |side| {
                calls.borrow_mut().push(Call::Prepare(side));
                Ok(())
            },
            |seed| {
                calls.borrow_mut().push(Call::Mutate(seed));
                Ok(())
            },
            |side| {
                calls.borrow_mut().push(Call::Measure(side));
                Ok(side.pick(100.0, 200.0) + calls.borrow().len() as f64)
            },
        )
        .expect("interleave");

        use Side::{Baseline as B, Candidate as C};
        assert_eq!(
            calls.into_inner(),
            [
                Call::Prepare(C),
                Call::Prepare(B),
                Call::Prepare(C),
                Call::Prepare(B),
                Call::Mutate(0),
                Call::Measure(C),
                Call::Measure(B),
                Call::Mutate(1),
                Call::Measure(C),
                Call::Measure(B),
                Call::Mutate(2),
                Call::Measure(C),
                Call::Measure(B),
            ]
        );
        // Each timing is its side's base plus its place in the calls above.
        assert_eq!(candidate, [106.0, 109.0, 112.0]);
        assert_eq!(baseline, [207.0, 210.0, 213.0]);
    }

    /// A side whose first launch after the prepares is slow reads the same as
    /// the other: that launch is in the settling round, which is not counted.
    #[test]
    fn a_slow_first_launch_is_not_counted() {
        let mut launched = Vec::new();
        let (candidate, baseline) = interleave(
            1,
            true,
            2,
            |_| Ok(()),
            |_| Ok(()),
            |side| {
                let first = !launched.contains(&side);
                launched.push(side);
                Ok(if first { 500.0 } else { 10.0 })
            },
        )
        .expect("interleave");
        assert_eq!(candidate, [10.0, 10.0]);
        assert_eq!(baseline, [10.0, 10.0]);
    }

    /// A failure stops the run where it happened: nothing after it runs.
    #[test]
    fn interleave_stops_at_the_first_failure() {
        let calls = RefCell::new(Vec::new());
        let err = interleave(
            1,
            false,
            2,
            |side| {
                calls.borrow_mut().push(Call::Prepare(side));
                Ok(())
            },
            |seed| {
                calls.borrow_mut().push(Call::Mutate(seed));
                Ok(())
            },
            |side| {
                calls.borrow_mut().push(Call::Measure(side));
                if side == Side::Baseline {
                    anyhow::bail!("boom");
                }
                Ok(1.0)
            },
        )
        .expect_err("baseline measure fails");
        assert_eq!(err.to_string(), "boom");
        assert_eq!(
            calls.into_inner(),
            [
                Call::Prepare(Side::Candidate),
                Call::Prepare(Side::Baseline),
                Call::Mutate(0),
                Call::Measure(Side::Candidate),
                Call::Measure(Side::Baseline),
            ]
        );
    }
}
