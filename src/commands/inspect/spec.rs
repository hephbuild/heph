use crate::tui::session::SessionSlot;
use std::sync::Arc;

use clap_complete::engine::ArgValueCompleter;

use std::collections::BTreeMap;

use serde::Serialize;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::meta_json::{self, AttachView, DocView, EndpointView, ParamView};
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::spec::EngineTargetSpec;
use crate::tui::LogSink;

/// What `inspect spec` prints: the engine's spec (`spec`, `provider`) and,
/// beside it, the meta its provider returned (`doc`, `params`, `attach`,
/// `endpoints`). The meta has the shape `heph query --json` gives those fields.
/// It is never part of `spec`, because a driver does not see it.
#[derive(Serialize)]
struct SpecView<'a> {
    #[serde(flatten)]
    spec: &'a EngineTargetSpec,
    doc: Option<DocView>,
    params: BTreeMap<String, ParamView>,
    attach: Vec<AttachView>,
    endpoints: Vec<EndpointView>,
}

impl<'a> SpecView<'a> {
    fn new(spec: &'a EngineTargetSpec) -> Self {
        let meta = spec.meta.as_deref();
        Self {
            spec,
            doc: meta_json::doc(meta),
            params: meta_json::params(meta),
            attach: meta_json::attach(meta),
            endpoints: meta_json::endpoints(meta),
        }
    }
}

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    // The output is JSON with or without the flag. It has no field table,
    // because the shape follows the engine and is not stable.
    #[command(flatten)]
    pub out: output::DocArgs,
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
    let json = args.out.clone();
    run_engine_command_out(
        format!("Spec {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    crate::tui::paused!(ctx, { json.print(&(), &cancelled) })?;
                }
                return Err(missing);
            }
            // `get_spec` may run provider targets, recording rich failures in `rs`;
            // `finalize` prefers those over the returned error and prints on success.
            let res = Arc::clone(&engine).get_spec(rs.clone(), &addr).await;
            crate::commands::errors::finalize(&ctx, &rs, res, None, |spec| {
                json.print(&SpecView::new(&spec), &cancelled)
            })
            .await
        },
    )
    .await
}
