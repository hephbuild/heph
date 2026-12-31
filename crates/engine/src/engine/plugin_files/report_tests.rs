//! What a [`Report`] says when, over synthetic time. The events of real
//! downloads are `crates/e2e`'s (`plugin_files/downloads.rs`).

use hcore::events::{BuildEvent, BuildEventKind as K};
use hplugin_store::Watch as _;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::engine::{Config, Engine};

struct Fx {
    engine: Arc<Engine>,
    _dir: tempfile::TempDir,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
    Fx {
        engine: Arc::new(engine),
        _dir: dir,
    }
}

impl Fx {
    fn request(&self) -> (Arc<RequestState>, UnboundedReceiver<BuildEvent>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (self.engine.new_state_with_events(false, Some(tx)), rx)
    }
}

fn who(rs: &RequestState, addr: &str) -> Who {
    Who::target(rs, &hmodel::htaddr::parse_addr(addr).expect("addr"))
}

/// The events so far, in short, whatever the download's id is.
fn told(rx: &mut UnboundedReceiver<BuildEvent>) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|ev| match ev.kind {
            K::PluginAssetDownloadStart { plugin, asset, .. } => format!("start {plugin} {asset}"),
            K::PluginAssetDownloadProgress {
                bytes, total_bytes, ..
            } => format!("{bytes}/{total_bytes:?}"),
            K::PluginAssetDownloadRetry {
                attempt, reason, ..
            } => format!("retry {attempt} {reason}"),
            K::PluginAssetDownloadEnd { outcome, error, .. } => format!("{outcome:?} {error:?}"),
            K::PluginAssetWaitStart { addr, .. } => format!("+{addr}"),
            K::PluginAssetWaitEnd { addr, .. } => format!("-{addr}"),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// However many writes a download makes, its progress is reported at most every
/// 250 ms, with the bytes written by then. A download that ends sooner reports
/// no progress.
#[tokio::test]
async fn progress_is_bounded() {
    let fx = fx();
    let (rs, mut rx) = fx.request();
    let report = Arc::new(Report::new("p", "x"));
    let seat = report.seat(who(&rs, "//a:b"));
    report.trying();
    report.total(20_000);
    let start = Instant::now();
    assert_eq!(told(&mut rx), ["start p x", "+//a:b"]);

    // 20,000 writes over 2 s.
    for i in 1..=20_000u32 {
        report.wrote_at(1, start + Duration::from_micros(100) * i);
    }
    let progress = told(&mut rx);
    assert!((7..=8).contains(&progress.len()), "{progress:?}");
    let last: u64 = progress
        .last()
        .and_then(|p| p.split_once("/Some(20000)"))
        .expect("the size")
        .0
        .parse()
        .expect("bytes");
    assert!(last > 17_000, "{last}");

    report.end(&anyhow::Ok(()));
    drop(seat);
    assert_eq!(told(&mut rx), ["Done None", "-//a:b"]);

    let report = Arc::new(Report::new("p", "tiny"));
    let seat = report.seat(who(&rs, "//a:b"));
    report.trying();
    let start = Instant::now();
    for i in 1..=200u32 {
        report.wrote_at(1, start + Duration::from_millis(1) * i);
    }
    report.end(&anyhow::Ok(()));
    drop(seat);
    assert_eq!(
        told(&mut rx),
        ["start p tiny", "+//a:b", "Done None", "-//a:b"]
    );
}

/// A request that joins late is told how the download stands: its start, then
/// the retry it waits for. One that leaves while another stays is told of an
/// end, and nothing after it. A target with two seats waits once.
#[tokio::test]
async fn each_request_hears_a_whole_story() {
    let fx = fx();
    let ((a, mut a_rx), (b, mut b_rx)) = (fx.request(), fx.request());
    let report = Arc::new(Report::new("p", "x"));
    let first = report.seat(who(&a, "//a:1"));
    let again = report.seat(who(&a, "//a:1"));
    report.trying();
    let err = anyhow::anyhow!("no route to host").context("GET http://h/x");
    report.retrying(1, Duration::from_secs(1), &err);

    let late = report.seat(who(&b, "//b:1"));
    assert_eq!(
        told(&mut b_rx),
        ["start p x", "retry 1 no route to host", "+//b:1"]
    );
    drop(late);
    assert_eq!(told(&mut b_rx), ["-//b:1", "Cancelled None"]);

    drop(first);
    report.trying();
    report.end(&Err::<(), _>(err));
    drop(again);
    assert_eq!(
        told(&mut a_rx),
        [
            "start p x",
            "+//a:1",
            "retry 1 no route to host",
            "0/None",
            "Failed Some(\"no route to host\")",
            "-//a:1",
        ]
    );
    assert!(told(&mut b_rx).is_empty());
}

/// Neither an asset nobody had to download, nor a wait that began once the
/// download was over, says anything.
#[tokio::test]
async fn without_a_download_nothing_is_told() {
    let fx = fx();
    let (rs, mut rx) = fx.request();
    let report = Arc::new(Report::new("p", "x"));
    let seat = report.seat(who(&rs, "//a:b"));
    report.end(&anyhow::Ok(()));
    drop(seat);
    assert!(told(&mut rx).is_empty());

    report.trying();
    report.end(&anyhow::Ok(()));
    drop(report.seat(who(&rs, "//a:b")));
    assert!(told(&mut rx).is_empty());
}
