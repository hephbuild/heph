//! The build events of an on-demand asset download, and its retries.

use heph::engine::event::{BuildEvent, BuildEventKind as K};
use heph::engine::request_state::RequestState;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;

/// One request and the events it was sent.
struct Request {
    e: Arc<Engine>,
    rs: Arc<RequestState>,
    rx: UnboundedReceiver<BuildEvent>,
}

impl Request {
    fn new(e: &Arc<Engine>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            e: Arc::clone(e),
            rs: e.new_state_with_events(false, Some(tx)),
            rx,
        }
    }

    fn start(&self, addr: &str) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let addr = heph::htaddr::parse_addr(addr).expect("parse addr");
        let (e, rs) = (Arc::clone(&self.e), Arc::clone(&self.rs));
        tokio::spawn(async move {
            e.result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(|_| ())
        })
    }

    async fn run(&self, addr: &str) -> anyhow::Result<()> {
        self.start(addr).await.expect("join")
    }

    /// The next event about a download.
    async fn next(&mut self) -> K {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), self.rx.recv());
            let ev = ev.await.expect("an event in time").expect("an event");
            if about_download(&ev.kind) {
                return ev.kind;
            }
        }
    }

    /// Every event about a download that is left.
    fn rest(&mut self) -> Vec<K> {
        std::iter::from_fn(|| self.rx.try_recv().ok())
            .map(|ev| ev.kind)
            .filter(about_download)
            .collect()
    }
}

fn about_download(kind: &K) -> bool {
    json!(kind)
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("PluginAsset"))
}

/// The events without their progress, each as its JSON without `type`'s
/// prefix, and the id of the one download they are all about.
fn story(events: &[K]) -> (Vec<Value>, u64) {
    let mut ids = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for kind in events {
        let mut ev = json!(kind);
        let id = ev.as_object_mut().and_then(|ev| ev.remove("id"));
        ids.insert(id.as_ref().and_then(Value::as_u64).expect("an id"));
        if !matches!(kind, K::PluginAssetDownloadProgress { .. }) {
            out.push(ev);
        }
    }
    assert_eq!(ids.len(), 1, "one download: {events:?}");
    (out, ids.pop_first().expect("an id"))
}

fn started() -> Value {
    json!({"type": "PluginAssetDownloadStart", "plugin": "p", "asset": "x"})
}

fn ended(outcome: &str, bytes: usize) -> Value {
    json!({"type": "PluginAssetDownloadEnd", "outcome": outcome, "bytes": bytes})
}

fn wait(what: &str, addr: &str) -> Value {
    json!({"type": format!("PluginAssetWait{what}"), "addr": addr})
}

/// The events name the waiting target. The bytes go up to the announced size,
/// with a bounded rate of events. An asset that is already there has no
/// events, in this engine and in the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_tells_its_start_progress_and_end() {
    let fx = Fx::new();
    let slow = Duration::from_millis(1200);
    fx.server.set("/x", vec![Resp::Trickle(X.to_vec(), slow)]);
    let e = fx.engine(&[fx.default_spec()]);
    let mut r = Request::new(&e);
    let at = Instant::now();
    r.run("//pkg:c").await.expect("c");
    let took = at.elapsed();
    let events = r.rest();
    let (told, _) = story(&events);
    assert_eq!(
        told,
        [
            started(),
            wait("Start", "//pkg:c"),
            ended("done", X.len()),
            wait("End", "//pkg:c"),
        ]
    );
    let progress: Vec<(u64, Option<u64>)> = events
        .iter()
        .filter_map(|k| match k {
            K::PluginAssetDownloadProgress {
                bytes, total_bytes, ..
            } => Some((*bytes, *total_bytes)),
            _ => None,
        })
        .collect();
    assert!(!progress.is_empty(), "{events:?}");
    assert!(
        progress.len() as u128 <= took.as_millis() / 250,
        "{progress:?} in {took:?}"
    );
    assert!(progress.is_sorted(), "{progress:?}");
    let size = Some(X.len() as u64);
    assert!(progress.iter().all(|(b, t)| *b > 0 && *t == size));

    r.run("//pkg:c2").await.expect("c2");
    assert!(r.rest().is_empty(), "this engine has it");
    let home = fx.dir.path().join("home2");
    let e = fx.engine_at(Some(&home), &fx.store(), &[fx.default_spec()]);
    let mut r = Request::new(&e);
    r.run("//pkg:c").await.expect("c");
    assert!(r.rest().is_empty(), "the store has it");
    assert_eq!(fx.server.hits("/x"), 1);
}

/// An on-demand download retries after transient errors, as at start-up, and
/// its events report the retries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_error_on_demand_is_retried() {
    let fx = Fx::new();
    let busy = Resp::Status("503 Service Unavailable");
    fx.server.set("/x", vec![busy, Resp::Body(X.to_vec())]);
    let e = fx.engine(&[fx.default_spec()]);
    let mut r = Request::new(&e);
    r.run("//pkg:c").await.expect("the 503 is retried");
    assert_eq!(fx.server.hits("/x"), 2);
    let events = r.rest();
    assert_eq!(
        story(&events).0,
        [
            started(),
            wait("Start", "//pkg:c"),
            json!({"type": "PluginAssetDownloadRetry", "attempt": 1, "wait_ms": 1000,
                   "reason": "HTTP 503"}),
            ended("done", X.len()),
            wait("End", "//pkg:c"),
        ]
    );
    let again = |k: &K| matches!(k, K::PluginAssetDownloadProgress { bytes: 0, .. });
    assert!(events.iter().any(again), "the wait's end: {events:?}");
}

/// Two targets of one request wait for one download. A second request that
/// joins gets the events of the same download. When the second request is
/// cancelled, it gets an end event, and the download goes on for the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_targets_share_one_download() {
    let fx = Fx::new();
    let slow = Duration::from_millis(2500);
    fx.server.set("/x", vec![Resp::Trickle(X.to_vec(), slow)]);
    let e = fx.engine(&[fx.default_spec()]);
    let (mut a, mut b) = (Request::new(&e), Request::new(&e));
    let (c, c2) = (a.start("//pkg:c"), a.start("//pkg:c2"));
    fx.server.wait_for_hits("/x", 1).await;

    let c3 = b.start("//pkg:c3");
    let mut b_events = Vec::new();
    while !matches!(b_events.last(), Some(K::PluginAssetWaitStart { .. })) {
        b_events.push(b.next().await);
    }
    b.rs.ctoken().cancel();
    c3.await.expect("join").expect_err("cancelled");
    b_events.extend(b.rest());
    let (b_told, b_id) = story(&b_events);
    assert_eq!(b_told.first(), Some(&started()));
    assert_eq!(b_told.get(1), Some(&wait("Start", "//pkg:c3")));
    assert_eq!(b_told.get(2), Some(&wait("End", "//pkg:c3")));
    assert_eq!(b_told.get(3).expect("an end")["outcome"], "cancelled");
    assert_eq!(b_told.len(), 4);
    assert!(!c.is_finished(), "the download goes on");

    c.await.expect("join").expect("c");
    c2.await.expect("join").expect("c2");
    let (mut told, id) = story(&a.rest());
    assert_eq!(id, b_id);
    assert_eq!(told.remove(0), started());
    let mut want = vec![
        wait("Start", "//pkg:c"),
        wait("Start", "//pkg:c2"),
        wait("End", "//pkg:c"),
        wait("End", "//pkg:c2"),
        ended("done", X.len()),
    ];
    for list in [&mut told, &mut want] {
        list.sort_by_key(Value::to_string);
    }
    assert_eq!(told, want);
    assert_eq!(fx.server.hits("/x"), 1);
}

/// Cancelling a run ends the wait before a retry: no further request is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_run_stops_the_retry() {
    let fx = Fx::new();
    let busy = Resp::Status("503 Service Unavailable");
    fx.server.set("/x", vec![busy]);
    let e = fx.engine(&[fx.default_spec()]);
    let mut r = Request::new(&e);
    let c = r.start("//pkg:c");
    while !matches!(r.next().await, K::PluginAssetDownloadRetry { .. }) {}
    let at = Instant::now();
    r.rs.ctoken().cancel();
    let err = c.await.expect("join").expect_err("cancelled");
    assert!(
        at.elapsed() < Duration::from_millis(700),
        "{:?}",
        at.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    assert_eq!(
        story(&r.rest()).0,
        [wait("End", "//pkg:c"), ended("cancelled", 0)]
    );
    // Past the first wait, whose retry would be the second request.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fx.server.hits("/x"), 1);
}

/// A failure gives its reason in words. No event holds any part of a url: not
/// its user, its password, its query or its host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_download_tells_why_and_no_secret() {
    let fx = Fx::new();
    let path = "/x?token=s3cret";
    let base = fx.server.url("");
    let host = base.strip_prefix("http://").expect("http");
    let mut m = manifest(&fx.server.url("/"));
    m["assets"]["x"] =
        json!([{"url": format!("http://bob:hunter2@{host}{path}"), "checksum": sum(X)}]);
    let e = fx.engine(&[fx.spec("p", &m)]);
    let busy = Resp::Status("503 Service Unavailable");
    for (last, words) in [
        (Resp::Status("404 Not Found"), "HTTP 404"),
        (Resp::Body(X2.to_vec()), "checksum"),
    ] {
        fx.server.set(path, vec![busy.clone(), last]);
        let mut r = Request::new(&e);
        r.run("//pkg:c").await.expect_err("it fails");
        let (told, _) = story(&r.rest());
        let end = told
            .iter()
            .find(|k| k["type"] == "PluginAssetDownloadEnd")
            .expect("an end");
        assert_eq!(end["outcome"], "failed");
        assert!(end["error"].as_str().expect("why").contains(words), "{end}");
        let all = json!(told).to_string();
        assert!(all.contains("PluginAssetDownloadRetry"), "{all}");
        for secret in ["bob", "hunter2", "token", "s3cret", "http", host] {
            // Lowercase "http" can only come from a url: the reason says
            // `HTTP 404`.
            assert!(!all.contains(secret), "{secret} in {all}");
        }
    }
}

/// The events of a plugin's own `ctx.asset` download go to every open request.
/// They name no waiting target, because heph does not know of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_own_download_is_told_without_a_target() {
    let fx = Fx::new();
    let (e, ctx) = ctx_engine(&fx, &fx.store());
    let mut r = Request::new(&e);
    ctx.asset("x").await.expect("x");
    assert_eq!(story(&r.rest()).0, [started(), ended("done", X.len())]);
}
