//! The plugin's side: one provider, whose targets each show something else, and one driver.
//!
//! It is compiled into the test, and into a library of its own. So it uses nothing but
//! `plugin_abi` and the errors that heph knows, as a plugin would.

use hcore::hmemoizer::nest;
use hplugin::diagnostic::{Diagnostic, Stage, find_diagnostic};
use hplugin::error::{CancelledError, Exit, ProcessFailed, is_cancelled, process_exit};
use plugin_abi::agree::{Feature, Hello, PluginId};
use plugin_abi::link::{self, Link, PortFns};
use plugin_abi::protocol::ops::{driver, executor, heph, plugin, provider};
use plugin_abi::protocol::{PluginProtocol, pb, plugin_hello};
use plugin_abi::session::{self, Cx, Limits, Refs};
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Poll;

/// How many of the objects and running calls below there are, on whatever connection.
static ALIVE: AtomicU32 = AtomicU32::new(0);

pub fn alive() -> u32 {
    ALIVE.load(Ordering::SeqCst)
}

/// Counts whatever holds it.
struct Counted;

impl Counted {
    fn new() -> Self {
        ALIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the library exports.
#[derive(Debug)]
pub enum Fixture {}

pub fn hello(needs: &[&Feature]) -> Hello {
    #[expect(clippy::expect_used, reason = "there is no hello without the ledger")]
    plugin_hello("fixture 1.0", needs).expect("a hello")
}

pub fn accept(own: &Hello, theirs: &[u8], functions: PortFns) -> link::Answer {
    let id = PluginId {
        name: "fixture".to_owned(),
        ..PluginId::default()
    };
    let root = Arc::new(Root {
        _counted: Counted::new(),
    });
    let limits = Limits::default();
    let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
    session::accept::<PluginProtocol>(own, &id, &limits, theirs, functions, route)
}

impl link::Plugin for Fixture {
    fn accept(theirs: &[u8], _: Link, functions: PortFns) -> link::Answer {
        accept(&hello(&[]), theirs, functions)
    }

    fn refuse(why: &str) -> Vec<u8> {
        session::refuse(&hello(&[]), why)
    }

    fn error(text: &str) -> Vec<u8> {
        session::encode_error::<PluginProtocol>(text)
    }
}

struct Root {
    _counted: Counted,
}

impl plugin::Plugin for Root {
    async fn create(
        &self,
        request: pb::CreateRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::CreateReply, Refs)> {
        let name = request.config.name.as_deref().unwrap_or_default();
        let created = format!("created {name}");
        heph::Handle::new(cx.peer()).log(pb::LogRequestView {
            level: Some(pb::LogLevel::LOG_LEVEL_INFO.into()),
            target: Some("fixture"),
            message: Some(&created),
            ..Default::default()
        })?;
        let targets = Targets {
            _counted: Counted::new(),
        };
        let served = provider::Entry::new("targets", targets).serve(&cx.terms().features);
        let line = cx.line();
        let own = line.serve_component(&provider::ABILITIES, &served.implements, served.route)?;
        let mut refs = Refs::default();
        let mut provider = pb::Component::default()
            .with_name(served.name)
            .with_object(refs.push(own));
        provider.implements = served.implements.iter().map(|&n| n.to_owned()).collect();
        provider.kind = Some(pb::ProviderDecl::default().into());
        let runs = Runs {
            _counted: Counted::new(),
        };
        let served = driver::Entry::new("runs", runs).serve(&cx.terms().features);
        let own = line.serve_component(&driver::ABILITIES, &served.implements, served.route)?;
        let mut driver = pb::Component::default()
            .with_name(served.name)
            .with_object(refs.push(own));
        driver.kind = Some(pb::DriverDecl::default().into());
        let reply = pb::CreateReply {
            agreed: Some(line.agreed().to_vec()),
            components: vec![provider, driver],
            ..Default::default()
        };
        Ok((reply, refs))
    }

    fn set_log_filter(&self, _: pb::SetLogFilterRequest, _: Cx) {}
}

/// A driver that only says how it was told to run.
struct Runs {
    _counted: Counted,
}

impl driver::Driver for Runs {
    type Abilities = ();

    async fn parse(&self, _: pb::ParseRequest, _: Cx) -> anyhow::Result<pb::ParseReply> {
        anyhow::bail!("nobody parses with it")
    }

    async fn apply_transitive(
        &self,
        _: pb::ApplyTransitiveRequest,
        _: Cx,
    ) -> anyhow::Result<pb::ApplyTransitiveReply> {
        anyhow::bail!("nobody passes anything on")
    }

    async fn run(&self, request: pb::RunRequest, _: Refs, _: Cx) -> anyhow::Result<pb::RunReply> {
        anyhow::bail!("attached: {}", request.options.is_set())
    }
}

struct Targets {
    _counted: Counted,
}

impl provider::Provider for Targets {
    type Abilities = ();

    /// The answer depends on the target's name:
    /// - `needs-dep` is found, after it reported a dependency to heph.
    /// - `waits` tells heph that it has begun, and then waits until it is cancelled.
    /// - `fails` fails with plain texts.
    /// - `exits`, `stops` and `blames` fail with a typed error: a process that failed, a cancellation
    ///   that a memoizer shares, and a diagnostic.
    /// - `asks` fails with a text that says what it found in heph's own errors.
    /// - `result` and `asset` fail with the path that heph gave for an artifact or an asset. `asset`
    ///   fails with the refusal if the connection cannot carry assets.
    /// - Any other target is not found.
    async fn get(
        &self,
        request: pb::GetRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<pb::GetReply> {
        let _counted = Counted::new();
        polled_again().await;
        let executor = executor::Handle::new(refs.take(request.executor)?);
        let name = request.addr.name.as_deref().unwrap_or_default();
        match name {
            "needs-dep" => {
                note_dep(&executor, "dep")?;
                let spec = pb::TargetSpec {
                    addr: request.addr,
                    ..Default::default()
                };
                let found = pb::FoundTarget {
                    spec: spec.into(),
                    ..Default::default()
                };
                Ok(pb::GetReply {
                    outcome: Some(found.into()),
                    ..Default::default()
                })
            }
            "waits" => {
                note_dep(&executor, "begun")?;
                let reason = cx.cancelled().await;
                anyhow::bail!("stopped for {reason:?}")
            }
            "fails" => Err(anyhow::anyhow!("no such file").context("reading the target")),
            "exits" => {
                let failed = ProcessFailed::new("exit status: 3", Some(Exit::Code(3)));
                Err(anyhow::Error::new(failed).context("listing"))
            }
            "stops" => Err(nest(CancelledError.into()).context("building a tool")),
            "blames" => Err(Diagnostic::new(Stage::Eval, "a comma is missing").into()),
            "asks" => {
                let exit = executor.query(pb::QueryRequest::default()).await;
                let exit = exit.expect_err("heph fails it");
                let stop = executor.states_at(pb::StatesAtRequest::default()).await;
                let stop = stop.expect_err("heph fails it");
                anyhow::bail!(
                    "{:?}, a diagnostic: {}, a stop: {}",
                    process_exit(&exit),
                    find_diagnostic(&exit).is_some(),
                    is_cancelled(&stop)
                )
            }
            "result" => {
                let (reply, _refs) = executor.result(pb::ResultRequestView::default()).await?;
                let paths: Vec<_> = reply.view().artifacts.iter().map(|a| a.path).collect();
                anyhow::bail!("{paths:?}")
            }
            "asset" => {
                let asked = heph::Handle::new(cx.peer()).asset(pb::AssetRequest::default());
                match asked.map_err(anyhow::Error::msg)?.await?.asset {
                    Some(pb::asset_reply::Asset::File(file)) => anyhow::bail!("{:?}", file.path),
                    other => anyhow::bail!("no file: {other:?}"),
                }
            }
            _ => Ok(pb::GetReply {
                outcome: Some(pb::get_reply::NotFound::default().into()),
                ..Default::default()
            }),
        }
    }

    async fn list(
        &self,
        _: pb::ListRequest,
        _: Refs,
        _: Cx,
    ) -> anyhow::Result<(pb::ListReply, Refs)> {
        anyhow::bail!("nobody lists it")
    }

    async fn list_packages(
        &self,
        _: pb::ListPackagesRequest,
        _: Cx,
    ) -> anyhow::Result<(pb::ListPackagesReply, Refs)> {
        anyhow::bail!("nobody lists its packages")
    }

    async fn probe(
        &self,
        _: pb::ProviderProbeRequest,
        _: Cx,
    ) -> anyhow::Result<pb::ProviderProbeReply> {
        anyhow::bail!("nobody probes it")
    }
}

/// Returns to heph's `start` once, because a plugin may not call heph inside it. A real plugin moves
/// to a thread of its own instead.
async fn polled_again() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    })
    .await;
}

fn note_dep(executor: &executor::Handle, name: &str) -> anyhow::Result<()> {
    let addr = pb::AddrView {
        name: Some(name),
        ..Default::default()
    };
    executor.note_dep(pb::NoteDepRequestView {
        addr: addr.into(),
        ..Default::default()
    })?;
    Ok(())
}
