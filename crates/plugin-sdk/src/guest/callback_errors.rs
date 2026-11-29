//! E10: an error the host raises inside an executor callback, passed back by
//! the plugin, as the host decodes it. Each test crosses the seam both ways:
//! the host's executor behind [`HostExecutor`](hplugin_stabby::host::HostExecutor)
//! (`StableRemoteProvider::list` wraps it), the plugin's provider behind
//! [`make_dyn_provider`](crate::serve::make_dyn_provider), whose `list` calls the
//! callback and returns its error under a context of its own.

use anyhow::Result;
use futures::future::BoxFuture;
use hcore::hasync::{Cancellable, StdCancellationToken};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::diagnostic::{HintKind, find_diagnostic};
use hplugin::eresult::EResult;
use hplugin::error::{CancelledError, CycleError, is_cancelled};
use hplugin::provider::{
    ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
    ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    ProviderExecutor, State,
};
use hplugin_stabby::load_stable::StableRemoteProvider;
use std::sync::Arc;

/// Every executor callback the guest wraps.
const CALLBACKS: [&str; 4] = ["note_dep", "result", "query", "states_under"];

fn dep() -> Addr {
    Addr::new(PkgBuf::from("dep"), "x".to_string(), Default::default())
}

/// A host executor whose every callback fails with `(self.0)()`.
struct FailingExec(fn() -> anyhow::Error);

impl ProviderExecutor for FailingExec {
    fn note_dep<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { Err((self.0)()) })
    }
    fn result<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
        Box::pin(async move { Err((self.0)()) })
    }
    fn query<'a>(
        &'a self,
        _m: &'a Matcher,
        _skip: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Addr>>> {
        Box::pin(async move { Err((self.0)()) })
    }
    fn states_under<'a>(&'a self, _prefix: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
        Box::pin(async move { Err((self.0)()) })
    }
}

/// A provider whose `list` of package `<callback>` calls that callback and
/// fails with its error, under `listing via <callback>`.
struct CallsBack;

impl Provider for CallsBack {
    fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
        Ok(ConfigResponse { name: "cb".into() })
    }
    fn list<'a>(
        &'a self,
        req: ListRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>> {
        Box::pin(async move {
            let exec = req.executor;
            let callback = req.package.as_str().to_owned();
            let failed = match callback.as_str() {
                "note_dep" => exec.note_dep(&dep()).await.err(),
                "result" => exec.result(&dep()).await.err(),
                "query" => exec.query(&Matcher::Label("x".into()), &[]).await.err(),
                _ => exec.states_under(&PkgBuf::from("dep")).await.err(),
            };
            let e = failed.unwrap_or_else(|| anyhow::anyhow!("the callback did not fail"));
            Err(e.context(format!("listing via {callback}")))
        })
    }
    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }
    fn get<'a>(
        &'a self,
        _req: GetRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
        Box::pin(async { Err(GetError::NotFound) })
    }
    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ct: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<ProbeResponse>> {
        Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// The host's error for listing package `callback` of the plugin `cb` over a
/// host executor that fails with `host`.
fn list_error(callback: &str, host: fn() -> anyhow::Error) -> anyhow::Error {
    let provider = StableRemoteProvider::new(
        crate::serve::make_dyn_plugin_provider("cb", Arc::new(CallsBack)),
        "cb",
    )
    .expect("load");
    let tok = StdCancellationToken::new();
    let listed = futures::executor::block_on(provider.list(
        ListRequest {
            request_id: String::new(),
            package: PkgBuf::from(callback),
            states: vec![],
            executor: Arc::new(FailingExec(host)),
        },
        &tok,
    ));
    match listed {
        Err(e) => e,
        Ok(mut items) => match items.next() {
            Some(Err(e)) => e,
            _ => panic!("{callback}: the listing did not fail"),
        },
    }
}

/// A host error the plugin passed back is the plugin's error: its diagnostic
/// names the plugin, keeps the host's message (its whole chain) under the
/// plugin's and the callback's names, says the failure is heph's, and is
/// capped and escaped on decode. The plugin's own context stays above it.
#[test]
fn callback_error_returns_as_text_blamed_on_plugin() {
    fn host() -> anyhow::Error {
        anyhow::anyhow!("disk \x1b[31mred\x1b[0m {}", "x".repeat(10_000))
            .context("host resolving //dep:x")
    }
    for callback in CALLBACKS {
        let err = list_error(callback, host);
        assert!(
            !is_cancelled(&err) && !plugin_abi::convert::is_cycle(&err),
            "{callback}: {err:#}"
        );
        let d =
            find_diagnostic(&err).unwrap_or_else(|| panic!("{callback}: no diagnostic: {err:#}"));
        assert_eq!(d.plugin.as_deref(), Some("cb"), "{callback}");
        assert!(
            d.message.starts_with(&format!(
                "plugin `cb`: host callback `{callback}` failed: host resolving //dep:x: disk "
            )),
            "{callback}: {}",
            d.message
        );
        assert!(
            !d.message.contains('\x1b'),
            "{callback}: control bytes escaped: {}",
            d.message
        );
        assert!(
            d.truncated && d.message.len() < 10_000,
            "{callback}: capped"
        );
        assert!(
            d.hints
                .iter()
                .any(|h| h.kind == HintKind::Other && h.text == super::CALLBACK_HINT),
            "{callback}: {:?}",
            d.hints
        );
        assert!(
            format!("{err:#}").starts_with(&format!(
                "listing via {callback}: plugin `cb`: host callback"
            )),
            "{callback}: {err:#}"
        );
    }
}

/// A host cancel inside a callback stays a cancel: `KIND_CANCELLED` on the
/// plugin's reply, a `CancelledError` again on the host.
#[test]
fn callback_cancel_returns_as_kind_cancelled() {
    fn host() -> anyhow::Error {
        anyhow::Error::new(CancelledError).context("waiting on //dep:x")
    }
    for callback in CALLBACKS {
        let err = list_error(callback, host);
        assert!(is_cancelled(&err), "{callback}: {err:#}");
        assert!(find_diagnostic(&err).is_none(), "{callback}: {err:#}");
    }
}

/// A host cycle inside a callback stays a cycle: `KIND_CYCLE` on the plugin's
/// reply, a `CycleError` again on the host, which still names the cycle's
/// path and says "cyclic dependency detected" once.
#[test]
fn callback_cycle_returns_as_kind_cycle() {
    fn host() -> anyhow::Error {
        anyhow::Error::new(CycleError::through(dep()))
    }
    for callback in CALLBACKS {
        let err = list_error(callback, host);
        assert!(plugin_abi::convert::is_cycle(&err), "{callback}: {err:#}");
        assert!(!is_cancelled(&err), "{callback}: {err:#}");
        let cycle = hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
        assert_eq!(cycle.path, vec![dep()], "{callback}: {err:#}");
        assert_eq!(
            format!("{err:#}"),
            format!("listing via {callback}: cyclic dependency detected through //dep:x"),
        );
    }
}

/// A cycle behind a context of the host's own keeps both through every
/// callback: the guest's error names the host's whole ring under the host's
/// text, not only the address it asked for (CQ-4; `note_dep` and `result`
/// since review round 3). The path crosses typed both ways (the callback's
/// `cycle_path`, the reply's `Error.path`), so an address whose text does
/// not parse back as one (`//dep:not an addr`) is still on it (U44).
#[test]
fn callback_cycle_keeps_the_hosts_chain() {
    fn b() -> Addr {
        Addr::new(PkgBuf::from("dep"), "y".to_string(), Default::default())
    }
    fn odd() -> Addr {
        Addr::new(
            PkgBuf::from("dep"),
            "not an addr".to_string(),
            Default::default(),
        )
    }
    fn host() -> anyhow::Error {
        anyhow::Error::new(CycleError {
            path: vec![dep(), b(), dep()],
        })
        .context("host resolving //dep:x")
    }
    fn host_odd() -> anyhow::Error {
        anyhow::Error::new(CycleError {
            path: vec![dep(), odd(), dep()],
        })
        .context("host resolving //dep:x")
    }
    // The cycle over a cause of its own: the host's chain does not end with
    // the cycle's text, and the host's context still crosses alone (its
    // outcome's `context`), never cut out of its whole chain.
    fn host_over_cause() -> anyhow::Error {
        anyhow::anyhow!("io: refused")
            .context(CycleError {
                path: vec![dep(), b(), dep()],
            })
            .context("host resolving //dep:x")
    }
    for callback in CALLBACKS {
        let want = format!(
            "listing via {callback}: host resolving //dep:x: cyclic dependency detected: //dep:x → //dep:y → //dep:x"
        );
        for host in [host as fn() -> anyhow::Error, host_over_cause] {
            let err = list_error(callback, host);
            assert_eq!(format!("{err:#}"), want);
            let cycle =
                hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
            assert_eq!(cycle.path, [dep(), b(), dep()], "{callback}: {err:#}");
        }

        let err = list_error(callback, host_odd);
        let cycle = hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
        assert_eq!(cycle.path, [dep(), odd(), dep()], "{callback}: {err:#}");
        assert_eq!(
            format!("{err:#}")
                .matches("cyclic dependency detected")
                .count(),
            1,
            "{callback}: {err:#}"
        );
    }
}

/// A host ring is held to a wire path's bounds on the guest too
/// (`cycle_path_from_pb`'s): one with a control character in an address, or
/// over the address cap, is not kept. `note_dep` and `result` then name the
/// address they asked about; `query` and `states_under` asked about none, so
/// their cycle names no path. Either way the host's context stays and the
/// cycle is said once.
#[test]
fn callback_cycle_ring_out_of_bounds_is_not_kept() {
    fn ctl() -> anyhow::Error {
        let bad = Addr::new(PkgBuf::from("dep"), "y\nz".to_string(), Default::default());
        anyhow::Error::new(CycleError {
            path: vec![dep(), bad, dep()],
        })
        .context("host resolving //dep:x")
    }
    fn long() -> anyhow::Error {
        anyhow::Error::new(CycleError {
            path: vec![dep(); plugin_abi::convert::CYCLE_PATH_CAP + 1],
        })
        .context("host resolving //dep:x")
    }
    for host in [ctl as fn() -> anyhow::Error, long] {
        for callback in CALLBACKS {
            let err = list_error(callback, host);
            let cycle =
                hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
            let (path, said) = match callback {
                "note_dep" | "result" => {
                    (vec![dep()], "cyclic dependency detected through //dep:x")
                }
                _ => (vec![], "cyclic dependency detected"),
            };
            assert_eq!(cycle.path, path, "{callback}: {err:#}");
            assert_eq!(
                format!("{err:#}"),
                format!("listing via {callback}: host resolving //dep:x: {said}"),
            );
        }
    }
}
