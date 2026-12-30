//! `states_at` across the seam: the guest's executor over the host's, and what
//! reached the engine's. Which method ran is the point: `states_at`'s fallback
//! gives the same states, so a test of the answer alone passes without it.

use super::GuestExecutor;
use crate::capabilities::on_a_host_with;
use anyhow::Result;
use futures::executor::block_on;
use futures::future::BoxFuture;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::eresult::EResult;
use hplugin::provider::{ProviderExecutor, State};
use hplugin_stabby::host::HostExecutor;
use plugin_abi::convert_stabby::HostCapabilities;
use std::sync::{Arc, Mutex};

/// A host executor where every package declares one state and has one package
/// below it, recording each states call as `<method> <package>`.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Recorder {
    fn record(&self, method: &str, pkg: &PkgBuf) {
        let mut calls = self.0.lock().expect("calls");
        calls.push(format!("{method} {pkg}"));
    }

    fn calls(&self) -> Vec<String> {
        self.0.lock().expect("calls").clone()
    }
}

fn state(pkg: &str) -> State {
    State {
        package: PkgBuf::from(pkg),
        provider: "go".into(),
        state: Default::default(),
    }
}

impl ProviderExecutor for Recorder {
    fn result<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
        Box::pin(async { anyhow::bail!("unused") })
    }
    fn query<'a>(
        &'a self,
        _m: &'a Matcher,
        _skip: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Addr>>> {
        Box::pin(async { anyhow::bail!("unused") })
    }
    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
        self.record("states_under", prefix);
        let below = format!("{prefix}/below");
        Box::pin(async move { Ok(vec![state(prefix.as_str()), state(&below)]) })
    }
    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
        self.record("states_at", pkg);
        Box::pin(async move { Ok(vec![state(pkg.as_str())]) })
    }
}

type Call = for<'a> fn(&'a GuestExecutor, &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>>;
const STATES_AT: Call = |exec, pkg| exec.states_at(pkg);
const STATES_UNDER: Call = |exec, pkg| exec.states_under(pkg);

/// The packages `call(pkg)` answers for in a plugin whose host reported `caps`,
/// and what reached that host's engine.
fn across(caps: HostCapabilities, call: Call, pkg: &str) -> (Vec<String>, Vec<String>) {
    let host = Arc::new(Recorder::default());
    let guest = GuestExecutor::new(HostExecutor::wrap_inline(
        Arc::clone(&host) as Arc<dyn ProviderExecutor>
    ));
    let pkg = PkgBuf::from(pkg);
    let states = on_a_host_with(caps, || block_on(call(&guest, &pkg))).expect("states");
    let packages = states
        .into_iter()
        .map(|s| s.package.into_string())
        .collect();
    (packages, host.calls())
}

/// A host that announced `states_at` runs it, and never the subtree walk.
#[test]
fn an_announced_states_at_reaches_the_hosts() {
    for pkg in ["big", "a/b", "", "données/日本"] {
        assert_eq!(
            across(HostCapabilities::current(), STATES_AT, pkg),
            (vec![pkg.to_string()], vec![format!("states_at {pkg}")]),
        );
    }
}

/// A host that did not (0.26.1 and older) is asked for the subtree, and the
/// guest keeps the package's own states.
#[test]
fn an_unannounced_states_at_filters_the_subtree() {
    let older = HostCapabilities::current().with_states_at(false);
    assert_eq!(
        across(older, STATES_AT, "big"),
        (
            vec!["big".to_string()],
            vec!["states_under big".to_string()]
        ),
    );
}

/// An ordinary `states_under` is one whatever the host announced.
#[test]
fn states_under_still_asks_for_the_subtree() {
    let subtree = vec!["big".to_string(), "big/below".to_string()];
    for announced in [true, false] {
        let caps = HostCapabilities::current().with_states_at(announced);
        assert_eq!(
            across(caps, STATES_UNDER, "big"),
            (subtree.clone(), vec!["states_under big".to_string()]),
        );
    }
}

/// A package's text can be a user's: one written as a request, or as anything
/// else in the reserved space, asks the host nothing and declares nothing.
#[test]
fn a_package_text_with_a_nul_never_selects_a_request() {
    let nothing = (Vec::new(), Vec::new());
    for announced in [true, false] {
        let caps = HostCapabilities::current().with_states_at(announced);
        for pkg in ["\0states_at\0big", "\0states_at\0", "\0", "\0other\0big"] {
            assert_eq!(across(caps, STATES_UNDER, pkg), nothing, "{pkg:?}");
            assert_eq!(across(caps, STATES_AT, pkg), nothing, "{pkg:?}");
        }
        assert_eq!(across(caps, STATES_AT, "big\0x"), nothing);
    }
}
