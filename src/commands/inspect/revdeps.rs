use crate::tui::session::SessionSlot;
use std::sync::Arc;

use anyhow::Context;
use clap_complete::engine::ArgValueCompleter;
use futures::StreamExt;

use super::deps::DepOrigin;
use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{require_target, resolve_addr};
use crate::engine::Dependent;
use crate::htaddr::Addr;
use crate::htmatcher::Matcher;
use crate::htpkg::{self, PkgBuf};
use crate::tui::{BufferedStdout, LogSink};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target whose users to find: a `//pkg:name` or relative (`:name`,
    /// `./pkg:name`) address, or a path to an existing file (sugar for its `fs`
    /// file target)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    /// Restrict the search to packages matching this matcher (e.g. //pkg/...);
    /// defaults to the whole workspace
    #[arg(long, value_name = "PACKAGE_MATCHER")]
    pub scope: Option<String>,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<RevdepRow>,
}

/// `heph inspect revdeps --json`: one element per dependent, as it is found.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct RevdepRow {
    /// A target that declares the given target as a direct input, or a
    /// credential one of whose sources reaches it.
    addr: Addr,
    /// For a credential, how its sources reach the target, in chain order;
    /// absent for a target that declares it as an input.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    via: Vec<RevdepVia>,
}

/// One way a credential's source reaches the target: the same `origin` and
/// `source` as the target's row in `inspect deps` of the credential.
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct RevdepVia {
    /// The source's position in the credential's `sources`, counted from 1.
    source: usize,
    /// How the source reaches the target, the same word as `inspect deps`'
    /// `origin` for the target's row under the credential: one of
    /// `source_credentials`, `delegate`, `producer`, `source_tools`,
    /// `source_runner`.
    origin: DepOrigin,
}

impl RevdepRow {
    fn new(d: Dependent) -> Self {
        Self {
            addr: d.addr,
            via: d
                .via
                .into_iter()
                .map(|(source, kind)| RevdepVia {
                    source,
                    origin: DepOrigin::of_reach(kind),
                })
                .collect(),
        }
    }
}

/// A dependent's text line: its address alone, a credential's too, so the
/// listing pipes into another command. How a credential's sources reach the
/// target is `--json`'s `via`.
fn plain_line(d: &Dependent) -> String {
    d.addr.format()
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
    // The target whose reverse dependencies (users) we want.
    let addr = resolve_addr(args.addr.as_ref())?;
    // Packages to search for users (whole workspace by default).
    let scope = match &args.scope {
        Some(s) => htpkg::parse(s.as_str(), &crate::engine::get_cwp()?)
            .with_context(|| format!("parse scope {s}"))?,
        None => Matcher::PackagePrefix(PkgBuf::from("")),
    };
    let json = args.out.clone();
    run_engine_command_out(
        format!("Revdeps {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            // A target that does not exist has no dependents to answer with:
            // "nothing depends on it" would read as a pass (GRAPH-12).
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    let none = std::iter::empty::<RevdepRow>();
                    crate::tui::paused!(ctx, { json.list_iter(none, &|| false) })?;
                }
                return Err(missing);
            }
            // Stream dependents as they are found and print incrementally. Resolving
            // in-scope targets records rich failures in `rs`, which `finalize`
            // prefers over the returned error.
            let gaps = crate::engine::Gaps::new(crate::htquery::format(&scope));
            let dependents = Arc::clone(&engine).revdeps(
                rs.clone(),
                addr,
                &scope,
                crate::engine::Discovery::keep_going_unless(rs.fail_fast(), &gaps),
            );
            if json.enabled() {
                let cancelled = || rs.ctoken().is_cancelled();
                let mut list = json.printer().start_list()?;
                let rows = dependents.map(|dependent| dependent.map(RevdepRow::new));
                // A closed stdout stops the walk: the stream is dropped unpolled.
                let res = list.push_stream(rows).await;
                return crate::commands::errors::finalize(&ctx, &rs, res, Some(&gaps), |flow| {
                    // Closed only when the walk is whole (D10).
                    if flow == output::Flow::Continue && gaps.is_empty() {
                        list.finish(&cancelled)?;
                    }
                    Ok(())
                })
                .await;
            }
            let out = BufferedStdout::new(&ctx);
            let res: anyhow::Result<()> = async {
                futures::pin_mut!(dependents);
                while let Some(dependent) = dependents.next().await {
                    out.println(plain_line(&dependent?));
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
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        output::check_keys(&RevdepRow {
            addr,
            via: vec![RevdepVia {
                source: 1,
                origin: DepOrigin::Producer,
            }],
        })
        .unwrap();
    }

    /// A credential's line is its address alone, like any dependent's, so
    /// the listing pipes into another command; `--json` says how its sources
    /// reach the target.
    #[test]
    fn a_credential_line_is_its_address_alone() {
        use crate::engine::credential_reach::ReachKind;
        let cred = Dependent {
            addr: crate::htaddr::parse_addr("//auth:kube").unwrap(),
            via: vec![(1, ReachKind::Tool), (3, ReachKind::Runner)],
        };
        assert_eq!(plain_line(&cred), "//auth:kube");
        let row = serde_json::to_value(RevdepRow::new(cred)).unwrap();
        assert_eq!(
            row,
            serde_json::json!({
                "addr": "//auth:kube",
                "via": [
                    {"source": 1, "origin": "source_tools"},
                    {"source": 3, "origin": "source_runner"},
                ],
            })
        );
    }
}
