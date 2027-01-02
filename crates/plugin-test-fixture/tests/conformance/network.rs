//! heph asks a driver to check a connection from where the command of a target runs.

use crate::driver::{def, elsewhere, empty_def, full_def_of_heph, named_dep, of, with};
use crate::harness::Scenario;
use crate::link::Link;
use crate::runner::failures;
use hcore::hasync::StdCancellationToken;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::driver::NetworkCheckRequest;
use hplugin::driver::targetdef::TargetDef;
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::script::WAITING;
use serde_json::{Map, Value as Json, json};
use std::time::Duration;

/// The answer of `d` for the target of `def`, after `more` has changed the request.
async fn check(
    d: &dyn ManagedDriver,
    def: &Json,
    token: &StdCancellationToken,
    more: impl FnOnce(&mut NetworkCheckRequest<'_>),
) -> anyhow::Result<Json> {
    let target = TargetDef::from_plain(def)?;
    let helper = ["/heph é".to_owned(), String::new()];
    let mut request = NetworkCheckRequest::new(&target, "/check".into(), "example.com", &helper);
    more(&mut request);
    Ok(d.check_network(request, token).await?.to_plain())
}

/// What a driver gets for a check, and what heph makes of each answer.
pub async fn network_checks(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("network_checks")?;
    let stops = json!({"error": {"frames": ["stopped"], "typed": {"cancelled": null}}});
    let answers = json!({
        "//p:ran": [{"reply": {"Ran": {"stdout": "connected é\n", "unset_env": ["A", "B"]}}}],
        "//p:silent": [{"reply": {"Ran": {"stdout": "", "unset_env": []}}}],
        "//p:refused": [{"reply": {"Refused": {"reason": "no shell é", "said": "a\nb"}}}],
        "//p:no_reason": [{"reply": {"Refused": {"reason": "", "said": ""}}}],
        "//p:panics": [{"panic": "the script says so"}],
    });
    let answers = with(&failures(), &answers);
    let replies: Vec<&String> = answers
        .as_object()
        .into_iter()
        .flat_map(Map::keys)
        .collect();
    let others = json!({
        "//p:waits": [{"await_cancel": null}, stops],
        "*": [{"reply": "FromHeph"}],
    });
    let script = json!({"drivers": {"d": {"check_network": with(&answers, &others)}}});
    let loaded = s.load(link, &script, json!({}))?;
    let (d, live) = (of(&loaded, "d")?, StdCancellationToken::new());

    let (full, empty) = (full_def_of_heph(), empty_def());
    let full = check(d, &full, &live, |request| {
        request.request_id = "r";
        request.ca_bundle = Some("/cas é/all.pem".into());
        request.tree_root_path = "/root é".into();
        request.cwd = Some("/cwd é".into());
        request.base_env = Some(vec![("A".into(), "é".into()), ("B".into(), "".into())]);
        request.limit = Duration::from_millis(1500);
    });
    s.got("full", full.await);
    let empty = check(d, &empty, &live, |request| {
        request.base_env = Some(Vec::new());
    });
    s.got("empty", empty.await);
    let bare = |addr: &str| def(addr, &Json::Null);
    let bares = replies.iter().map(|addr| (addr.as_str(), bare(addr)));
    let named = [("named", named_dep())];
    for (what, def) in named.into_iter().chain(elsewhere()).chain(bares) {
        s.got(what, check(d, &def, &live, |_| {}).await);
    }

    let (token, from) = (StdCancellationToken::new(), s.here()?);
    let waits = bare("//p:waits");
    let cancels = async {
        s.says(WAITING, from).await?;
        token.cancel();
        anyhow::Ok(())
    };
    let (came, told) = tokio::join!(check(d, &waits, &token, |_| {}), cancels);
    told?;
    s.got("//p:waits", came);
    s.check(loaded).await
}
