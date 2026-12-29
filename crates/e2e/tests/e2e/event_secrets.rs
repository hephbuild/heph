//! A secret that heph knows is in no event that a hook gets, whoever's text quotes it: the login
//! command of a remote cache, a target that was never handed the secret, a BUILD file that a walk
//! skips. A hook of a plugin copies these texts as they are.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;
use anyhow::Context as _;
use heph::engine::credential::Chain;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::fault_provider::{FaultProvider, Faults, Heard};
use heph::engine::hook::Hook;
use heph::engine::{Discovery, Gaps, OutputMatcher, RemoteCacheDef, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use heph::pluginstatictarget::Target;
use heph::{pluginexec, pluginhttp};
use std::sync::{Arc, Mutex};

/// What `//auth:held` yields. Made up.
const SECRET: &str = "EVENT-SECRET-0123456789";

/// Notes every event.
#[derive(Default)]
struct Notes(Mutex<Vec<BuildEvent>>);

impl Hook for Notes {
    fn name(&self) -> String {
        "notes".to_owned()
    }

    fn on_event(&self, event: &BuildEvent) {
        self.0.lock().expect("the events").push(event.clone());
    }

    fn on_close(&self) {}
}

/// A workspace with a remote cache that names `//auth:cache`. Nothing listens there: its credential
/// always fails.
fn workspace(hook: Arc<Notes>) -> anyhow::Result<htestkit::Workspace> {
    workspace_with(hook, |builder| builder)
}

/// [`workspace`], with what `more` adds.
fn workspace_with(
    hook: Arc<Notes>,
    more: impl FnOnce(htestkit::WorkspaceBuilder) -> htestkit::WorkspaceBuilder,
) -> anyhow::Result<htestkit::Workspace> {
    let cache = RemoteCacheDef {
        name: "shared".to_owned(),
        uri: "http://127.0.0.1:1/cache".to_owned(),
        read: true,
        write: true,
        concurrency: 4,
        endpoint: None,
        region: None,
        credential: Some(parse_addr("//auth:cache")?),
    };
    let builder = htestkit::WorkspaceBuilder::new()?
        .with_remote_caches(vec![cache])
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_managed_driver(Box::new(pluginhttp::Driver))
        .with_engine(move |engine| engine.register_hook(hook).expect("a hook"));
    let ws = more(builder).build()?;
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "held", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo 'token {SECRET} has expired' >&2; exit 3"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
"#
        ),
    );
    // `reads` has no credential. Its driver quotes what `writes` made.
    ws.write_build_file(
        "app",
        r#"
target(name = "writes", driver = "bash", out = "url.txt", credentials = ["//auth:held"],
       run = "printf '%s' \"$TOKEN\" > url.txt")
target(name = "reads", driver = "http_fetch", out = "asset", url = "${read://app:writes}")
"#,
    );
    ws.write_build_file("broken", &format!("fail(\"no access with {SECRET}\")\n"));
    Ok(ws)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_known_secret_is_in_no_event_of_a_hook() -> anyhow::Result<()> {
    let notes = Arc::new(Notes::default());
    let ws = workspace(notes.clone())?;
    // From here on heph knows the secret, as it does a token that has lapsed since.
    let held = parse_addr("//auth:held")?;
    ws.engine
        .acquire_credential(&ws.engine.new_state(), &held, &Chain::root())
        .await?;

    let rs = ws.engine.new_state_with_events(false, None);
    let matcher = Matcher::Or(vec![
        Matcher::PackagePrefix(PkgBuf::from("app")),
        Matcher::PackagePrefix(PkgBuf::from("broken")),
    ]);
    let gaps = Gaps::new("//app/... || //broken/...");
    let options = ResultOptions {
        discovery: Discovery::KeepGoing(gaps.clone()),
        ..Default::default()
    };
    let engine = ws.engine.clone();
    let ran = engine.result(rs.clone(), &matcher, OutputMatcher::All, &options);
    let ran = tokio::time::timeout(std::time::Duration::from_secs(120), ran).await;
    drop(ran.context("the run hung")?);
    // As a command does at its end.
    rs.emit(gaps.report().to_event());
    common::drain(rs).await;

    let events = std::mem::take(&mut *notes.0.lock().expect("the events"));
    // Each text that quoted the secret is there, and still says the rest.
    let has = |what: &str, found: &dyn Fn(&BuildEventKind) -> bool| {
        let kinds = || events.iter().map(|e| format!("{:?}\n", e.kind));
        let there = events.iter().any(|e| found(&e.kind));
        assert!(
            there,
            "no event of {what}:\n{}",
            kinds().collect::<String>()
        );
    };
    has(
        "the cache",
        &|kind| matches!(kind, BuildEventKind::RemoteCacheDisabled { reason, .. } if reason.contains("has expired")),
    );
    has("the reader", &|kind| {
        matches!(kind, BuildEventKind::ResultEnd { addr, failure: Some(failure), .. }
            if addr.format() == "//app:reads"
                && format!("{failure:?}").contains("resolved to"))
    });
    has("the skipped package", &|kind| {
        matches!(kind, BuildEventKind::SelectionIncomplete { .. })
            && format!("{kind:?}").contains("no access with")
    });

    let mut leaks = Vec::new();
    for event in &events {
        let text = serde_json::to_string(event)?;
        if text.contains(SECRET) {
            leaks.push(text);
        }
    }
    assert!(
        leaks.is_empty(),
        "{} leak:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
    Ok(())
}

/// A provider that builds a target hears that it failed, and which target is to blame. It does not hear
/// the failure's own words, which can quote what the provider was never handed. The words are in the
/// failure's record, blanked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_hears_no_secret_of_what_it_builds() -> anyhow::Result<()> {
    // What it builds, and what the record of that failure says beside the secret: a run, an address and
    // a driver's name that are wrong.
    let cases = [
        ("reads", "resolved to"),
        ("address", "not an address"),
        ("driver", "no-driver-"),
    ];
    let from = |name: &str| parse_addr(&format!("//gen:{name}")).expect("an address");
    let built = |name: &str| parse_addr(&format!("//app:{name}")).expect("an address");
    let heard = Heard::default();
    let faults = Faults {
        builds: cases.map(|(name, _)| (from(name), built(name))).to_vec(),
        heard: Some(heard.clone()),
        ..Faults::default()
    };
    let targets = cases.map(|(name, _)| Target {
        addr: from(name).format(),
        driver: "bash".to_owned(),
        run: Some("true".to_owned()),
        ..Target::default()
    });
    let provider = FaultProvider::new(targets.into(), faults)?;
    let ws = workspace_with(Arc::default(), |builder| {
        builder.with_provider(move |_| Box::new(provider))
    })?;
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "writes", driver = "bash", out = "url.txt", credentials = ["//auth:held"],
       run = "printf '%s' \"$TOKEN\" > url.txt")
target(name = "reads", driver = "http_fetch", out = "asset", url = "${{read://app:writes}}")
target(name = "address", driver = "bash", run = "true", deps = ["not an address {SECRET}"])
target(name = "driver", driver = "no-driver-{SECRET}", run = "true")
"#
        ),
    );
    let held = parse_addr("//auth:held")?;
    ws.engine
        .acquire_credential(&ws.engine.new_state(), &held, &Chain::root())
        .await?;

    for (name, says) in cases {
        let rs = ws.engine.new_state();
        let matcher = Matcher::Addr(from(name));
        let options = ResultOptions::default();
        let engine = ws.engine.clone();
        let ran = engine.result(rs.clone(), &matcher, OutputMatcher::All, &options);
        let ran = tokio::time::timeout(std::time::Duration::from_secs(120), ran).await;
        assert!(ran.context("the run hung")?.is_err(), "{name} must fail");

        let texts = std::mem::take(&mut *heard.lock());
        let [(addr, text)] = texts.as_slice() else {
            anyhow::bail!("{name}: heard {} errors", texts.len());
        };
        assert_eq!(*addr, built(name));
        assert!(!text.contains(SECRET), "{name}: {text}");
        assert!(!text.contains(says), "{name}: {text}");
        let marker = format!("dependency failed (root: {})", addr.format());
        assert!(text.contains(&marker), "{name}: {text}");

        // The failure did quote the secret.
        let records = rs.take_failures();
        let records = format!("{records:?}");
        assert!(records.contains(says), "{name}: {records}");
        assert!(records.contains("[redacted]"), "{name}: {records}");
        assert!(!records.contains(SECRET), "{name}: {records}");
    }
    Ok(())
}
