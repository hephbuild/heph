//! E10: an error the host raises inside an executor callback, passed back by
//! the plugin, as the host decodes it. Each test crosses the seam both ways:
//! the host's executor behind [`HostExecutor`](hplugin_stabby::host::HostExecutor)
//! (`StableRemoteProvider::list` wraps it), the plugin's provider behind
//! [`make_dyn_provider`](crate::old_serve::make_dyn_provider), whose `list` calls the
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
use plugin_abi::convert_stabby::HostCapabilities;
use std::sync::Arc;

/// Every executor callback the guest wraps.
const CALLBACKS: [&str; 5] = ["note_dep", "result", "query", "states_under", "states_at"];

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
    fn states_at<'a>(&'a self, _pkg: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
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
                "states_at" => exec.states_at(&PkgBuf::from("dep")).await.err(),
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
/// host executor that fails with `host`, on a host announcing every capability:
/// without `states_at`'s, that callback is a `states_under` one.
fn list_error(callback: &str, host: fn() -> anyhow::Error) -> anyhow::Error {
    crate::capabilities::on_a_host_with(HostCapabilities::current(), || {
        list_error_of_host(callback, host)
    })
}

fn list_error_of_host(callback: &str, host: fn() -> anyhow::Error) -> anyhow::Error {
    let provider = StableRemoteProvider::new(
        crate::old_serve::make_dyn_plugin_provider("cb", Arc::new(CallsBack)),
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
/// names only the plugin and the callback, and says the failure is heph's.
/// The host's chain crosses under it as its causes, frame for frame, each
/// capped and escaped on decode. The plugin's own context stays above it.
#[test]
fn callback_error_is_the_plugins_with_the_hosts_chain_as_causes() {
    fn host() -> anyhow::Error {
        anyhow::anyhow!("disk \x1b[31mred\x1b[0m {}", "x".repeat(10_000))
            .context("host resolving //dep:x")
    }
    for callback in CALLBACKS {
        let err = list_error(callback, host);
        assert!(
            !is_cancelled(&err) && !plugin_abi::convert_stabby::is_cycle(&err),
            "{callback}: {err:#}"
        );
        let d =
            find_diagnostic(&err).unwrap_or_else(|| panic!("{callback}: no diagnostic: {err:#}"));
        assert_eq!(d.plugin.as_deref(), Some("cb"), "{callback}");
        assert_eq!(
            d.message,
            format!("plugin `cb`: host callback `{callback}` failed"),
        );
        let chain = plugin_abi::convert_stabby::chain_frames(
            &err,
            Some(plugin_abi::convert_stabby::Typed::Diagnostic),
        );
        assert_eq!(chain.frames, [format!("listing via {callback}")]);
        let [ctx, cause] = &chain.causes[..] else {
            panic!("{callback}: the host's two frames: {:?}", chain.causes);
        };
        assert_eq!(ctx, "host resolving //dep:x", "{callback}");
        assert!(cause.starts_with("disk "), "{callback}: {cause}");
        assert!(
            !cause.contains('\x1b'),
            "{callback}: control bytes escaped: {cause}"
        );
        assert!(cause.len() < 10_000, "{callback}: capped");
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

/// A host cancel inside a callback stays a cancel: the `Cancelled` arm on
/// the plugin's reply, a `CancelledError` again on the host.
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

/// A host cycle inside a callback stays a cycle: the `Cycle` arm on the
/// plugin's reply, a `CycleError` again on the host, which still names the cycle's
/// path and says "cyclic dependency detected" once.
#[test]
fn callback_cycle_returns_as_kind_cycle() {
    fn host() -> anyhow::Error {
        anyhow::Error::new(CycleError::through(dep()))
    }
    for callback in CALLBACKS {
        let err = list_error(callback, host);
        assert!(
            plugin_abi::convert_stabby::is_cycle(&err),
            "{callback}: {err:#}"
        );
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
/// since review round 3). The path crosses typed both ways (the cycle arm of
/// the callback outcome's wire `Error` and of the reply's), so an address
/// whose text does not parse back as one (`//dep:not an addr`) is still on
/// it (U44).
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
    // The cycle over a cause of its own: the host's context crosses above
    // the cycle and its cause below it, each a frame of its own, never cut
    // out of the whole chain's text.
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
        for (host, cause) in [
            (host as fn() -> anyhow::Error, ""),
            (host_over_cause, ": io: refused"),
        ] {
            let err = list_error(callback, host);
            assert_eq!(format!("{err:#}"), format!("{want}{cause}"));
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
/// address they asked about; the others asked about none, so their cycle names
/// no path. Either way the host's context stays and the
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
            path: vec![dep(); plugin_abi::convert_stabby::CYCLE_PATH_CAP + 1],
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

/// The bounds of [`callback_cycle_ring_out_of_bounds_is_not_kept`] are
/// inclusive: a ring of exactly `CYCLE_PATH_CAP` addresses whose fields come
/// to exactly `MESSAGE_CAP` bytes (`//p:a`, 2 bytes each) is kept whole
/// through every callback.
#[test]
fn callback_cycle_ring_at_the_caps_is_kept() {
    fn at_caps() -> anyhow::Error {
        let a = Addr::new(PkgBuf::from("p"), "a".to_string(), Default::default());
        anyhow::Error::new(CycleError {
            path: vec![a; plugin_abi::convert_stabby::CYCLE_PATH_CAP],
        })
        .context("host resolving //dep:x")
    }
    assert_eq!(
        plugin_abi::convert_stabby::CYCLE_PATH_CAP * 2,
        hcore::diagnostic::MESSAGE_CAP,
        "the ring sits at both bounds"
    );
    for callback in CALLBACKS {
        let err = list_error(callback, at_caps);
        let cycle = hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
        assert_eq!(
            cycle.path.len(),
            plugin_abi::convert_stabby::CYCLE_PATH_CAP,
            "{callback}"
        );
        assert_eq!(
            cycle.path.first().map(ToString::to_string).as_deref(),
            Some("//p:a")
        );
    }
}

/// A callback's failure as the guest's reply sends it on, per arm. An
/// untyped host chain is the causes of the guest's diagnostic, frame for
/// frame (an empty frame included, nothing joined), and the host reads
/// them back under that diagnostic. A cycle and a cancel cross as
/// themselves, with the host's frames above and below them as they came.
#[test]
fn a_callback_failure_crosses_on_frame_for_frame() {
    use plugin_abi::convert_stabby::{
        ChainFrames, Typed, addr_to_pb, chain_frames, error_from_pb_of, error_to_pb,
    };
    use plugin_abi::pb;
    use plugin_abi::pb::error::Typed as WireTyped;
    fn texts(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }
    // The host's wire error, encoded as an outcome carries it.
    let failed = |typed, frames: &[&str], causes: &[&str]| {
        let sent = pb::Error {
            kind: Some(pb::error::Kind::Other.into()),
            typed,
            frames: texts(frames),
            causes: texts(causes),
            ..Default::default()
        };
        super::callback_failed(
            "note_dep",
            Some("cb"),
            Some(&dep()),
            &buffa::Message::encode_to_vec(&sent),
        )
    };

    // Untyped: the host sends its whole chain as frames.
    let host = ["host resolving //dep:x", "", "io: refused"];
    let err = failed(None, &host, &[]);
    let wire = error_to_pb(&err);
    assert!(
        matches!(wire.typed, Some(WireTyped::Diagnostic(_))),
        "{:?}",
        wire.typed
    );
    assert!(wire.frames.is_empty(), "{:?}", wire.frames);
    assert_eq!(wire.causes, texts(&host));
    let back = error_from_pb_of(wire, hplugin::diagnostic::Stage::Spec, Some("cb"));
    let d = find_diagnostic(&back).expect("the guest's diagnostic");
    assert_eq!(d.message, "plugin `cb`: host callback `note_dep` failed");
    assert_eq!(
        chain_frames(&back, Some(Typed::Diagnostic)),
        ChainFrames {
            frames: vec![],
            causes: texts(&host),
        }
    );

    // Cycle: the path crosses typed, the frames around it as they came.
    let b = Addr::new(PkgBuf::from("dep"), "y".to_string(), Default::default());
    let ring = [dep(), b, dep()];
    let path = ring.iter().map(addr_to_pb).collect();
    let err = failed(
        Some(WireTyped::Cycle(Box::new(pb::error::Cycle {
            path,
            ..Default::default()
        }))),
        &["host resolving //dep:x"],
        &["", "io: refused"],
    );
    let cycle = hcore::hmemoizer::downcast_chain_ref::<CycleError>(&err).expect("the cycle");
    assert_eq!(cycle.path, ring);
    let wire = error_to_pb(&err);
    match &wire.typed {
        Some(WireTyped::Cycle(c)) => assert_eq!(c.path.len(), 3),
        other => panic!("a cycle: {other:?}"),
    }
    assert_eq!(wire.frames, ["host resolving //dep:x"]);
    assert_eq!(wire.causes, ["", "io: refused"]);

    // Cancelled: typed, its frames kept.
    let err = failed(
        Some(WireTyped::Cancelled(Box::default())),
        &["waiting on //dep:x"],
        &[""],
    );
    assert!(is_cancelled(&err), "{err:#}");
    assert!(find_diagnostic(&err).is_none(), "{err:#}");
    let wire = error_to_pb(&err);
    assert!(
        matches!(wire.typed, Some(WireTyped::Cancelled(_))),
        "{:?}",
        wire.typed
    );
    assert_eq!(wire.frames, ["waiting on //dep:x"]);
    assert_eq!(wire.causes, [""]);
}
