use crate::tui::session::SessionSlot;
use std::sync::Arc;

use clap_complete::engine::ArgValueCompleter;
use futures::{Stream, StreamExt, TryStreamExt};

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::meta_json::{self, AttachView, DocView, EndpointView, ParamView};
use crate::commands::progress_app::run_lenient_engine_command_out;
use crate::commands::run::QUERY_LANG_HELP;
use crate::commands::utils::{require_named_targets, resolve_matcher};
use crate::engine::driver::TargetAddr;
use crate::engine::request_state::RequestState;
use crate::engine::{Discovery, Engine, Gaps, get_cwp};
use crate::htaddr::Addr;
use crate::htmatcher::Matcher;
use crate::tui::{BufferedStdout, LogSink};
use std::collections::BTreeMap;

#[derive(clap::Args, Clone)]
#[command(
    override_usage = "heph query <TARGET_ADDRESS>\n       heph query <LABEL> <PACKAGE_MATCHER>\n       heph query -e <EXPR>",
    after_long_help = QUERY_LANG_HELP
)]
pub struct Args {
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
    /// Print the candidates as providers list them, without resolving each one: faster, but may list targets that do not exist
    ///
    /// Under --json only `addr`, `package` and `name` are filled in; every field read from the target is null.
    #[arg(long)]
    pub candidates: bool,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<QueryRow>,
}

/// `heph query --json`: one element per match, in the text output's order.
///
/// Plain `query` resolves every match's spec to confirm it exists, so the
/// spec's fields are free; under `--candidates` nothing is resolved and they
/// are null.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct QueryRow {
    /// The target's address.
    addr: Addr,
    /// Its package, as `heph inspect packages` prints it (`a/b`; empty at the
    /// root).
    package: String,
    /// Its name within the package.
    name: String,
    /// The labels the target declares; null under --candidates.
    labels: Option<Vec<String>>,
    /// The driver that runs it; null under --candidates.
    #[record(opt_in)]
    driver: Option<String>,
    /// Its declared inputs (`//pkg:name`, with an output group or filters
    /// when it names any), in the order the def declares them; null under
    /// --candidates and for a family the address leaves unbound.
    #[record(resolved)]
    deps: Option<Vec<TargetAddr>>,
    /// Its input hash, the key of its cache entry; null under --candidates
    /// and for a family the address leaves unbound.
    #[record(built)]
    hashin: Option<String>,
    /// Its doc (`{title, body}`); null when it has none, and under
    /// --candidates.
    #[record(opt_in)]
    doc: Option<DocView>,
    /// The params it declares, by name (`{"default": value-or-null}`; no
    /// default makes the target a family); null under --candidates.
    #[record(opt_in)]
    params: Option<BTreeMap<String, ParamView>>,
    /// Its attach entries, as declared; null under --candidates.
    #[record(opt_in)]
    attach: Option<Vec<AttachView>>,
    /// What it serves for a client to connect to (`{name, protocol, port}`),
    /// sorted by name; null under --candidates.
    #[record(opt_in)]
    endpoints: Option<Vec<EndpointView>>,
}

/// The fields of a [`QueryRow`] that cost something to fill in, decided once
/// from the selection.
#[derive(Debug, Clone, Copy)]
struct Wants {
    /// Any field read from the target: the spec, already resolved by plain
    /// `query`, carries `labels` and `driver`, and says whether `deps` and
    /// `hashin` exist (a family the address leaves unbound has neither).
    spec: bool,
    labels: bool,
    driver: bool,
    deps: bool,
    hashin: bool,
    doc: bool,
    params: bool,
    attach: bool,
    endpoints: bool,
}

impl Wants {
    fn new(out: &output::JsonArgs<QueryRow>, candidates: bool) -> Self {
        // A candidate is never resolved, so nothing read from the target is.
        let wants = |field| !candidates && out.wants(field);
        let labels = wants(QueryRow::LABELS);
        let driver = wants(QueryRow::DRIVER);
        let deps = wants(QueryRow::DEPS);
        let hashin = wants(QueryRow::HASHIN);
        let doc = wants(QueryRow::DOC);
        let params = wants(QueryRow::PARAMS);
        let attach = wants(QueryRow::ATTACH);
        let endpoints = wants(QueryRow::ENDPOINTS);
        Self {
            spec: labels || driver || deps || hashin || doc || params || attach || endpoints,
            labels,
            driver,
            deps,
            hashin,
            doc,
            params,
            attach,
            endpoints,
        }
    }
}

/// The [`QueryRow`] for `addr`. It computes only what `wants` names, so a field
/// nobody selected costs nothing.
async fn query_row(
    engine: Arc<Engine>,
    rs: Arc<RequestState>,
    wants: Wants,
    addr: Addr,
) -> anyhow::Result<QueryRow> {
    let spec = if wants.spec {
        // A memo hit: `query_existing` resolved it to confirm the match.
        Some(Arc::clone(&engine).get_spec(rs.clone(), &addr).await?)
    } else {
        None
    };
    // A family that `addr` does not bind has no def and no hash. Both are null
    // for it, so that one family does not fail the whole query.
    let family = spec.as_ref().is_some_and(|s| {
        s.meta
            .as_ref()
            .is_some_and(|m| !m.unbound_params(&addr).is_empty())
    });
    let deps = if wants.deps && !family {
        let def = Arc::clone(&engine).get_def(rs.clone(), &addr).await?;
        Some(
            def.target_def
                .inputs
                .iter()
                .map(|input| input.r#ref.clone())
                .collect(),
        )
    } else {
        None
    };
    let hashin = if wants.hashin && !family {
        Some(engine.meta(rs, &addr).await?.hashin)
    } else {
        None
    };
    // The meta sits beside the spec, so it is read without another resolve.
    let meta = spec.as_ref().map(|s| s.meta.as_deref());
    let meta_field = |wanted: bool| meta.filter(|_| wanted);
    Ok(QueryRow {
        doc: meta_field(wants.doc).and_then(meta_json::doc),
        params: meta_field(wants.params).map(meta_json::params),
        attach: meta_field(wants.attach).map(meta_json::attach),
        endpoints: meta_field(wants.endpoints).map(meta_json::endpoints),
        package: addr.package.as_str().to_owned(),
        name: addr.name.clone(),
        labels: spec
            .as_ref()
            .filter(|_| wants.labels)
            .map(|s| s.labels.clone()),
        driver: spec
            .as_ref()
            .filter(|_| wants.driver)
            .map(|s| s.driver.clone()),
        deps,
        hashin,
        addr,
    })
}

/// Push `query --json`'s row for each of `addrs` into `list` as it is found,
/// computing only the fields `out` selects. Rows are filled in a bounded window
/// and yielded in the walk's order, which is the order of the text output. A
/// closed stdout stops the walk: `addrs` is dropped unpolled. The list is left
/// open. The caller closes it only when the walk was whole, so a partial answer
/// does not parse as a complete one.
pub async fn push_json_rows<W: std::io::Write>(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    out: &output::JsonArgs<QueryRow>,
    candidates: bool,
    addrs: impl Stream<Item = anyhow::Result<Addr>>,
    list: &mut output::ListWriter<'_, QueryRow, W>,
) -> anyhow::Result<output::Flow> {
    let wants = Wants::new(out, candidates);
    let rows = addrs
        .map_ok(|addr| query_row(Arc::clone(engine), rs.clone(), wants, addr))
        .try_buffered(crate::engine::fanout::discovery_concurrency());
    list.push_stream(rows).await
}

/// The addrs `query` prints for `m`, in the walk's order: by default only
/// targets that exist, each match resolved to confirm it; with `candidates`,
/// the listing-level candidates unconfirmed. A candidate the walk rules out is
/// never resolved in either mode.
pub fn select<'a>(
    engine: Arc<Engine>,
    rs: Arc<RequestState>,
    m: &'a Matcher,
    discovery: Discovery,
    candidates: bool,
) -> impl Stream<Item = anyhow::Result<Addr>> + 'a {
    if candidates {
        engine.query(rs, m, discovery).left_stream()
    } else {
        engine.query_existing(rs, m, discovery).right_stream()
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
    let cwp = get_cwp()?;
    let m = resolve_matcher(&args.expr, &args.arg1, &args.arg2, &cwp, true)?;
    let candidates = args.candidates;
    let json = args.out.clone();
    run_lenient_engine_command_out(
        format!("Querying {}", crate::htquery::format(&m)),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            // What matched goes to stdout as it is found; what the walk could not
            // resolve is reported on stderr at the end, and fails the command.
            //
            // One address whose source file did not evaluate is not a gap. It
            // gives the file's box and exit 1, as `run` does. `--json` prints
            // `[]`, because nothing matched.
            if !candidates
                && let Matcher::Addr(addr) = &m
                && Arc::clone(&engine)
                    .record_file_culprit(rs.clone(), addr)
                    .await
            {
                if json.enabled() {
                    json.printer()
                        .start_list()?
                        .finish(&|| rs.ctoken().is_cancelled())?;
                }
                return crate::commands::errors::finalize(&ctx, &rs, Ok(()), None, |()| Ok(()))
                    .await;
            }
            // An exact address that names no target, alone or in a composite
            // `-e` (`//p:a || //p:typo`), gives `error: no target …` and exit 1,
            // as in every `inspect`. `--json` prints `[]`. A selector that
            // matches nothing is still an answer, with exit 0.
            if !candidates && let Err(missing) = require_named_targets(&engine, &rs, &m).await {
                if json.enabled() {
                    json.printer()
                        .start_list()?
                        .finish(&|| rs.ctoken().is_cancelled())?;
                }
                return Err(missing);
            }
            let gaps = Gaps::new(crate::htquery::format(&m));
            let stream = select(
                Arc::clone(&engine),
                rs.clone(),
                &m,
                Discovery::keep_going_unless(rs.fail_fast(), &gaps),
                candidates,
            );
            if json.enabled() {
                let cancelled = || rs.ctoken().is_cancelled();
                let mut list = json.printer().start_list()?;
                let res = push_json_rows(&engine, &rs, &json, candidates, stream, &mut list).await;
                return crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |flow| {
                    // The array is closed only when the walk is whole.
                    if flow == output::Flow::Continue && gaps.is_empty() {
                        list.finish(&cancelled)?;
                    }
                    Ok(())
                })
                .await;
            }
            tokio::pin!(stream);

            // Output is incremental, so addrs are printed before `finalize` runs; a
            // provider running a target mid-stream records rich failures in `rs`, which
            // `finalize` renders after the addrs already flushed. A whole-graph (`//...`)
            // query records the total graph size for telemetry inside `Engine::query`.
            let out = BufferedStdout::new(&ctx);
            let res: anyhow::Result<()> = async {
                while let Some(addr) = stream.try_next().await? {
                    out.println(addr.format());
                }
                Ok(())
            }
            .await;
            out.close().await;

            crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |_| Ok(())).await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_subset_of_fields() {
        let addr = crate::htaddr::parse_addr("//a/b:c").unwrap();
        let dep = TargetAddr {
            r#ref: crate::htaddr::parse_addr("//d:e").unwrap(),
            output: None,
            filters: Vec::new(),
        };
        output::check_keys(&QueryRow {
            package: "a/b".into(),
            name: "c".into(),
            labels: Some(vec!["test".into()]),
            driver: Some("exec".into()),
            deps: Some(vec![dep]),
            hashin: Some("h".into()),
            doc: Some(DocView {
                title: "t".into(),
                body: String::new(),
            }),
            params: Some(BTreeMap::from([(
                "test".into(),
                ParamView { default: None },
            )])),
            attach: Some(vec![AttachView {
                files: vec!["a_test.go".into()],
                line: None,
                pattern: None,
                bind: BTreeMap::new(),
            }]),
            endpoints: Some(vec![EndpointView {
                name: "debug".into(),
                protocol: "delve".into(),
                port: 2345,
            }]),
            addr,
        })
        .unwrap();
    }

    /// The default set is what plain `query` already has; `--candidates`
    /// reads nothing from the target, whatever is selected.
    #[test]
    fn wants_follow_the_selection_and_candidates() {
        let defaults = output::JsonArgs::<QueryRow>::try_parse_from(["--json"]).unwrap();
        let w = Wants::new(&defaults, false);
        assert!(w.spec && w.labels);
        assert!(!w.driver && !w.deps && !w.hashin);
        assert!(!w.doc && !w.params && !w.attach && !w.endpoints);

        let meta =
            output::JsonArgs::<QueryRow>::try_parse_from(["--fields", "addr,doc,params"]).unwrap();
        let w = Wants::new(&meta, false);
        assert!(w.spec && w.doc && w.params && !w.attach && !w.endpoints);

        let all = output::JsonArgs::<QueryRow>::try_parse_from(["--fields", "all"]).unwrap();
        let w = Wants::new(&all, false);
        assert!(w.spec && w.labels && w.driver && w.deps && w.hashin);
        let w = Wants::new(&all, true);
        assert!(!w.spec && !w.labels && !w.driver && !w.deps && !w.hashin);

        let addr_only = output::JsonArgs::<QueryRow>::try_parse_from(["--fields", "addr"]).unwrap();
        assert!(!Wants::new(&addr_only, false).spec);
    }
}
