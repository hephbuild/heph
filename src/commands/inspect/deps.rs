use crate::tui::session::SessionSlot;
use std::sync::Arc;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{Input, InputOrigin};
use crate::engine::error::TargetNotFoundError;
use crate::hmemoizer::downcast_chain_ref;
use crate::tui::{self, LogSink};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    /// Explore the dependency tree in an interactive TUI (requires a terminal)
    ///
    /// A terminal UI has no JSON form: `--json` lists the direct deps instead.
    #[arg(short = 'i', long = "interactive", conflicts_with = "output")]
    pub interactive: bool,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<DepRow<'static>>,
}

/// `heph inspect deps --json`: one element per declared input, in the order
/// the def declares them.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct DepRow<'a> {
    /// The input's reference: the target, with its output group and filters
    /// when it names any (`//pkg:name|out`).
    r#ref: &'a TargetAddr,
    /// Why the ref resolves to no target (`no target `x` in package //p`);
    /// null when it resolves. Set only when one of them is missing, and the
    /// command then exits 1.
    missing: Option<&'a str>,
    /// Where the target declared the input: the option it is listed in
    /// (`deps`, `tools`, …) or the reference it came from (`read` for
    /// `${read://…}`, `runtime_read` for `${runtime_read://…}`); null when
    /// the driver did not say.
    origin: Option<DepOrigin>,
    /// Whether the input's content reaches the target's cache key. False for
    /// a `${runtime_read://…}` reference, whose value is read at run and
    /// never hashed, and for a credential.
    hashed: bool,
}

impl<'a> DepRow<'a> {
    fn new(input: &'a Input, missing: Option<&'a str>) -> Self {
        Self {
            r#ref: &input.r#ref,
            missing,
            origin: DepOrigin::of(input.origin),
            hashed: input.hashed,
        }
    }
}

/// [`InputOrigin`] as `inspect deps --json` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum DepOrigin {
    Deps,
    RuntimeDeps,
    HashDeps,
    Tools,
    Scratch,
    Credentials,
    Read,
    Src,
    Runner,
    RuntimeRead,
}

impl DepOrigin {
    /// Exhaustive, so a new [`InputOrigin`] cannot reach the JSON unnamed.
    fn of(origin: InputOrigin) -> Option<Self> {
        Some(match origin {
            InputOrigin::Unspecified => return None,
            InputOrigin::Deps => Self::Deps,
            InputOrigin::RuntimeDeps => Self::RuntimeDeps,
            InputOrigin::HashDeps => Self::HashDeps,
            InputOrigin::Tools => Self::Tools,
            InputOrigin::Scratch => Self::Scratch,
            InputOrigin::Credentials => Self::Credentials,
            InputOrigin::Read => Self::Read,
            InputOrigin::Src => Self::Src,
            InputOrigin::Runner => Self::Runner,
            InputOrigin::RuntimeRead => Self::RuntimeRead,
        })
    }
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let addr = parse_addr_arg(&args.addr)?;

    if args.interactive {
        let (engine, shutdown) = bootstrap::new_engine(&global, session)?;
        if !tui::should_use_tui(global.no_tui) {
            anyhow::bail!("--interactive requires a terminal (stderr is not a TTY)");
        }
        return super::deps_explorer::run(engine, addr, sink, shutdown).await;
    }

    let json = args.out.clone();
    run_engine_command_out(
        format!("Deps {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    let none = std::iter::empty::<DepRow<'_>>();
                    crate::tui::paused!(ctx, { json.list_iter(none, &cancelled) })?;
                }
                return Err(missing);
            }
            // `get_def` may run provider targets, recording rich failures in `rs`;
            // `finalize` prefers those over the returned error and prints on success.
            let res = Arc::clone(&engine).get_def(rs.clone(), &addr).await;
            let res = match res {
                Err(e)
                    if downcast_chain_ref::<TargetNotFoundError>(&e)
                        .is_some_and(|nf| nf.addr != addr) =>
                {
                    // A declared dep that does not exist fails the def; the
                    // command that debugs it lists them anyway (GRAPH-17).
                    return marking_missing(&engine, &rs, &ctx, &addr, &json, e).await;
                }
                res => res,
            };
            crate::commands::errors::finalize(&ctx, &rs, res, None, |def| {
                let inputs = &def.target_def.inputs;
                if json.enabled() {
                    let rows = inputs.iter().map(|input| DepRow::new(input, None));
                    return json.list_iter(rows, &cancelled);
                }
                let mut stdout = std::io::stdout().lock();
                for input in inputs {
                    plain_line(&mut stdout, input, None).context("printing the deps")?;
                }
                Ok(())
            })
            .await
        },
    )
    .await
}

/// `inspect deps` of a target one of whose declared deps does not exist
/// (GRAPH-17): the refs its direct def declares, each that does not resolve
/// marked with why (`--json`: its `missing`), then the first missing one's
/// error, exit 1. `err` is `get_def`'s failure, the command's error when the
/// direct def does not parse either.
async fn marking_missing(
    engine: &Arc<crate::engine::Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    ctx: &crate::tui::AppContext,
    addr: &crate::htaddr::Addr,
    json: &output::JsonArgs<DepRow<'static>>,
    err: anyhow::Error,
) -> anyhow::Result<()> {
    let failed =
        || crate::commands::errors::finalize(ctx, rs, Err::<(), _>(err), None, |()| Ok(()));
    let def = match Arc::clone(engine)
        .get_direct_def(Arc::clone(rs), addr)
        .await
    {
        Ok(def) => def,
        Err(_) => return failed().await,
    };
    let mut missing = Vec::with_capacity(def.target_def.inputs.len());
    for input in &def.target_def.inputs {
        missing.push(engine.missing_target(rs, &input.r#ref.r#ref).await);
    }
    let cancelled = || rs.ctoken().is_cancelled();
    crate::tui::paused!(ctx, {
        if json.enabled() {
            let rows = def
                .target_def
                .inputs
                .iter()
                .zip(&missing)
                .map(|(input, m)| DepRow::new(input, why(m)));
            json.list_iter(rows, &cancelled)?;
        } else {
            let mut stdout = std::io::stdout().lock();
            for (input, m) in def.target_def.inputs.iter().zip(&missing) {
                plain_line(&mut stdout, input, why(m)).context("printing the deps")?;
            }
        }
    });
    match missing.into_iter().flatten().next() {
        Some(first) => Err(first.into()),
        // Every declared ref resolved: what failed was another one (a
        // transitive dep's), so `get_def`'s error is the answer.
        None => failed().await,
    }
}

/// Why a ref is missing, as its row says it.
fn why(m: &Option<crate::engine::MissingTarget>) -> Option<&str> {
    m.as_ref().map(|m| m.message.as_str())
}

/// One line of the text listing: the ref, then in parentheses, three spaces
/// on, whatever about the input its ref does not say: that it is a
/// credential the target names (`credentials = [...]`), which the target is
/// handed at run and whose content reaches no key, and why it is missing.
/// The ref stays the line's first field, so a script that takes the first
/// field still gets every ref.
fn plain_line(
    out: &mut impl std::io::Write,
    input: &Input,
    missing: Option<&str>,
) -> std::io::Result<()> {
    let r = &input.r#ref;
    match (
        crate::engine::credential::is_credential_input(input),
        missing,
    ) {
        (false, None) => writeln!(out, "{r}"),
        (true, None) => writeln!(out, "{r}   (credential)"),
        (false, Some(why)) => writeln!(out, "{r}   (missing: {why})"),
        (true, Some(why)) => writeln!(out, "{r}   (credential, missing: {why})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_subset_of_fields() {
        let r#ref = TargetAddr {
            r#ref: crate::htaddr::parse_addr("//a:b").unwrap(),
            output: Some("out".into()),
            filters: Vec::new(),
        };
        output::check_keys(&DepRow {
            r#ref: &r#ref,
            missing: Some("no target `b` in package //a"),
            origin: Some(DepOrigin::RuntimeRead),
            hashed: false,
        })
        .unwrap();
    }

    /// `-i` is a terminal UI, so it cannot be asked for as JSON.
    #[test]
    fn interactive_conflicts_with_the_output_flags() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: Args,
        }
        for flag in [&["--json"][..], &["--jq", "."], &["--fields", "ref"]] {
            let argv = [&["deps", "//a:b", "-i"][..], flag].concat();
            let err = Cli::try_parse_from(&argv).err().expect("refused");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{argv:?}"
            );
        }
    }
}
