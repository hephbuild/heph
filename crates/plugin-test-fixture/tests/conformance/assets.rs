//! The plugin's own asset files: what heph answers when the plugin asks for one,
//! what the plugin then reads, and what is left when either side stops.

use crate::driver::{def, of, parse};
use crate::ending::{stop, until};
use crate::harness::{PATIENCE, Record, Scenario};
use crate::link::{AssetTree, Assets, Link, Loaded};
use crate::provider;
use crate::run::run_as;
use crate::runner;
use anyhow::Context as _;
use futures::future::BoxFuture;
use hcore::hasync::StdCancellationToken;
use hplugin::function::{FnArgs, FnCallContext};
use hplugin::provider::NoopExecutor;
use plugin_test_fixture::provider::outcome_to_plain;
use plugin_test_fixture::script::{DROPPED, GATE, WAITING};
use serde_json::{Value as Json, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

/// The SHA-256 of the empty text, of `a` and of `b`.
const NOTHING: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const A: &str = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
const B: &str = "3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d";

/// What heph answers for one asset.
#[derive(Clone)]
enum Says {
    Tree(AssetTree),
    /// The tree, once [`Shelf::hand_over`] is notified.
    Held(AssetTree),
    Fails(Json),
    Never,
}

/// heph's side. It records what it is asked for, unless `quiet`.
struct Shelf {
    says: BTreeMap<String, Says>,
    record: Option<Record>,
    /// Notified when the plugin asks a question that is not answered at once.
    asked: Notify,
    hand_over: Arc<Notify>,
    /// How many questions heph is still working on.
    open: Arc<AtomicUsize>,
}

struct Open(Arc<AtomicUsize>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Assets for Shelf {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<AssetTree>> {
        let record = self.record.clone();
        if let Some(record) = &record {
            record.push(json!({"asked": "asset", "of": name}));
        }
        let says = self.says.get(name).cloned();
        self.open.fetch_add(1, Ordering::SeqCst);
        let open = Open(Arc::clone(&self.open));
        let hand_over = Arc::clone(&self.hand_over);
        if matches!(says, Some(Says::Never | Says::Held(_))) {
            self.asked.notify_one();
        }
        let name = name.to_owned();
        Box::pin(async move {
            let _open = open;
            match says {
                Some(Says::Tree(tree)) => Ok(tree),
                Some(Says::Held(tree)) => {
                    hand_over.notified().await;
                    Ok(tree)
                }
                Some(Says::Fails(error)) => Err(record.unwrap_or_default().fails("asset", &error)),
                Some(Says::Never) => std::future::pending().await,
                None => anyhow::bail!("plugin fixture has no asset {name:?}"),
            }
        })
    }
}

impl Shelf {
    async fn asked(&self) -> anyhow::Result<()> {
        self.asked.notified().await;
        Ok(())
    }

    /// How many questions heph is still working on.
    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Waits until heph works on no question.
    async fn idle(&self) {
        while self.open() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }
}

/// Gives the scenario's plugin a shelf. Nothing may hold the shelf once the plugin
/// is closed.
fn shelf(s: &mut Scenario, says: BTreeMap<String, Says>, quiet: bool) -> Arc<Shelf> {
    let shelf = Arc::new(Shelf {
        says,
        record: (!quiet).then(|| s.record.clone()),
        asked: Notify::new(),
        hand_over: Arc::new(Notify::new()),
        open: Arc::default(),
    });
    s.lend("heph's side of the plugin's files", &shelf);
    s.assets = Some(Arc::clone(&shelf) as _);
    shelf
}

/// Writes `path`, and the directories above it.
fn write(path: &Path, content: &str, executable: bool) -> anyhow::Result<()> {
    let above = path.parent().context("a file has a directory")?;
    std::fs::create_dir_all(above).context("an asset's directory")?;
    std::fs::write(path, content).context("an asset's file")?;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).context("its mode")
}

fn tree(root: PathBuf, files: &[(&str, &str, bool)]) -> AssetTree {
    let files = files.iter().map(|&(p, sum, x)| (p.into(), sum.into(), x));
    AssetTree {
        root,
        files: files.collect(),
    }
}

/// Every tree that heph can answer with, and invalid trees too. heph's own reader
/// never gives an invalid one, and the plugin detects them.
fn trees(s: &Scenario) -> anyhow::Result<Vec<(&'static str, AssetTree)>> {
    let dir = s.path("assets");
    let file = dir.join("a file");
    write(&file, "a", true)?;
    for (path, content, x) in [("z/b", "b", true), ("é", "", false), ("a", "a", false)] {
        write(&dir.join("tree").join(path), content, x)?;
    }
    std::fs::create_dir(dir.join("empty")).context("the empty asset")?;
    std::os::unix::fs::symlink("a", dir.join("tree/link")).context("a link")?;
    let long: Vec<_> = (0..3000).map(|i| format!("d/{i:04}")).collect();
    for path in &long {
        write(&dir.join("long").join(path), "", false)?;
    }
    let long = AssetTree {
        root: dir.join("long"),
        files: long
            .into_iter()
            .map(|p| (p, NOTHING.into(), false))
            .collect(),
    };
    let stored = dir.join("tree");
    Ok(vec![
        ("file", tree(file.clone(), &[("file", A, true)])),
        // Not sorted on purpose: the plugin sorts by path.
        (
            "tree",
            tree(
                stored.clone(),
                &[("é", NOTHING, false), ("z/b", B, true), ("a", A, false)],
            ),
        ),
        ("empty", tree(dir.join("empty"), &[])),
        ("long", long),
        // No checksum: this is a file of the plugin's own directory. The plugin
        // computes its checksum and reads its mode itself.
        (
            "local file",
            tree(file.clone(), &[("local file", "", false)]),
        ),
        (
            "local tree",
            tree(stored.clone(), &[("a", "", false), ("z/b", "", true)]),
        ),
        ("", tree(stored.clone(), &[("a", A, false)])),
        ("é", tree(stored.clone(), &[("a", A, false)])),
        ("no such root", tree(dir.join("none"), &[("a", A, false)])),
        (
            "a root that is not UTF-8",
            tree(PathBuf::from(OsString::from_vec(b"/\xff".to_vec())), &[]),
        ),
        (
            "files that are not there",
            tree(
                stored.clone(),
                &[("a", A, false), ("gone", A, false), ("lost", "", false)],
            ),
        ),
        (
            "files that are something else",
            tree(stored.clone(), &[("link", A, false), ("z", A, false)]),
        ),
        (
            "files that changed",
            tree(stored.clone(), &[("a", B, false), ("z/b", B, false)]),
        ),
        (
            "a bad checksum",
            tree(stored.clone(), &[("a", "abc", false)]),
        ),
        (
            "a file twice",
            tree(stored, &[("a", A, false), ("a", A, false)]),
        ),
        (
            "a file by another name",
            tree(file.clone(), &[("x", A, true)]),
        ),
        ("a file with no entry", tree(file, &[])),
    ])
}

/// One run, whose steps ask for each of `names`.
fn asks<'a>(names: impl IntoIterator<Item = &'a str>, end: &Json) -> Json {
    let mut steps: Vec<_> = names.into_iter().map(|n| json!({"asset": n})).collect();
    steps.push(end.clone());
    json!(steps)
}

/// The driver `d`, with the steps of its calls, and the function `reads`.
fn script(calls: &Json, reads: &Json) -> Json {
    json!({
        "drivers": {"d": calls},
        "functions": {"reads": {
            "signature": {"positional": [], "named": [], "returns": "Null"},
            "doc": "", "call": reads,
        }},
    })
}

/// Calls the function `reads`, which gets no cancellation token.
async fn reads(loaded: &Loaded) -> anyhow::Result<Json> {
    let ctx = FnCallContext {
        pkg: "p",
        root: Path::new("/ws"),
    };
    let f = crate::functions::function(loaded, "reads");
    let outcome = f.func.call(&ctx, FnArgs::default()).await?;
    Ok(outcome_to_plain(&outcome))
}

/// Runs `addr` as part of request `id`.
async fn run(
    s: &Scenario,
    loaded: &Loaded,
    addr: &str,
    id: &str,
    token: &StdCancellationToken,
) -> anyhow::Result<()> {
    let target = def(addr, &Json::Null);
    let d = of(loaded, "d")?;
    run_as(s, d, &target, (id, token), |_, _| Ok(())).await
}

/// What the plugin gets from each answer, including the bytes that it reads. A
/// failure arrives as a failure. It does not end the call, and the plugin may
/// return it to heph.
pub async fn assets(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("assets")?;
    let trees = trees(&s)?;
    let failures = runner::failures();
    let fails: BTreeMap<_, _> = failures
        .as_object()
        .into_iter()
        .flatten()
        .map(|(kind, steps)| {
            (
                kind.as_str(),
                steps.pointer("/0/error").cloned().unwrap_or_default(),
            )
        })
        .collect();
    let end = json!({"reply": {}});
    let runs = json!({
        "//p:trees": asks(trees.iter().map(|(n, _)| *n), &end),
        "//p:fails": asks(fails.keys().copied().chain(["panics", "missing"]), &json!({"fail_with_last": null})),
        // The second question reaches heph too, because neither side keeps an
        // answer.
        "//p:again": asks(["file", "missing", "file", "missing"], &end),
        "//p:local": asks(["local file"], &end),
    });
    let called = asks(
        ["tree", "file", "missing"],
        &json!({"fail_with_last": null}),
    );
    let mut says: BTreeMap<_, _> = trees
        .into_iter()
        .map(|(n, t)| (n.to_owned(), Says::Tree(t)))
        .collect();
    says.extend(
        fails
            .iter()
            .map(|(n, e)| ((*n).to_owned(), Says::Fails(e.clone()))),
    );
    says.insert("panics".to_owned(), Says::Fails(json!({"panic": null})));
    let shelf = shelf(&mut s, says, false);
    let loaded = s.load(link, &script(&json!({"run": runs}), &called), json!({}))?;
    let live = StdCancellationToken::new();
    for addr in ["//p:trees", "//p:fails", "//p:again"] {
        run(&s, &loaded, addr, "r", &live).await?;
    }
    s.got("reads", reads(&loaded).await);
    // The plugin compares a local file with what it first saw of it, so a file
    // that changes since then is noticed.
    write(&s.path("assets/a file"), "b", true)?;
    run(&s, &loaded, "//p:local", "r", &live).await?;
    shelf.idle().await;
    drop(shelf);
    s.check(loaded).await
}

/// The same answers to a provider that asks, with one call for each answer, so
/// that a strange one affects only its own line of the recording.
///
/// Two kinds are left out. heph's typed failures are in [`assets`]. Some answers
/// never come from heph's own reader, and the plugin or heph's converter would
/// report them in words of its own.
pub async fn provider_assets(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("provider_assets")?;
    let mut says: BTreeMap<_, _> = trees(&s)?
        .into_iter()
        .filter(|(name, _)| !["long", "a bad checksum", "a root that is not UTF-8"].contains(name))
        .map(|(name, tree)| (name.to_owned(), Says::Tree(tree)))
        .collect();
    says.insert("panics".to_owned(), Says::Fails(json!({"panic": null})));
    let names = says.keys().cloned().chain(["missing".to_owned()]);
    let names: Vec<_> = names.collect();
    let addr = |at: usize| format!("//p:asks_{at}");
    let gets = names.iter().enumerate();
    let gets = gets.map(|(at, name)| {
        let spec = json!({"addr": addr(at), "driver": "d"});
        let end = json!({"reply": {"spec": spec}});
        (addr(at), json!([{"asset": name}, end]))
    });
    let gets: serde_json::Map<_, _> = gets.collect();
    let shelf = shelf(&mut s, says, false);
    let loaded = s.load(link, &json!({"provider": {"get": gets}}), json!({}))?;
    let p = provider::of(&loaded)?;
    for at in 0..names.len() {
        let r = provider::get(p, &addr(at), &json!([]), Arc::new(NoopExecutor)).await;
        s.got(&addr(at), r);
    }
    shelf.idle().await;
    drop(shelf);
    s.check(loaded).await
}

/// A plugin that ships no files, like one that the configuration names by a path.
pub async fn assets_none(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("assets_none")?;
    let steps = asks(["file"], &json!({"fail_with_last": null}));
    let loaded = s.load(link, &script(&json!({"run": steps}), &steps), json!({}))?;
    run(&s, &loaded, "//p:t", "r", &StdCancellationToken::new()).await?;
    s.got("reads", reads(&loaded).await);
    s.check(loaded).await
}

/// How many times the test yields to the other tasks between the moment the
/// plugin may ask and heph's cancel. `None`: it cancels once heph works on the
/// question.
const TURNS: [Option<u32>; 13] = [
    Some(0),
    Some(1),
    Some(3),
    Some(10),
    Some(30),
    Some(100),
    Some(200),
    Some(400),
    Some(800),
    Some(1600),
    Some(5000),
    None,
    None,
];

/// heph cancels the run that asks: before the run asks, while the question is on
/// its way, and while heph works on it. The plugin gets a cancellation as the
/// answer, and heph has dropped the question by the time the run ends. After a
/// cancel, the run gets no file.
pub async fn assets_cancel(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("assets_cancel")?;
    let end = json!({"reply": {}});
    let runs = json!({
        "//p:told_first": [{"await_cancel": null}, {"asset": "file"}, end],
        "//p:asks": [{"gate": "asks"}, {"asset": "never"}, {"asset": "file"}, end],
    });
    let file = s.path("file");
    write(&file, "a", false)?;
    let says = [
        ("never".to_owned(), Says::Never),
        (
            "file".to_owned(),
            Says::Tree(tree(file, &[("file", A, false)])),
        ),
    ];
    // Whether the question reaches heph depends on timing, so it is not recorded.
    let shelf = shelf(&mut s, says.into(), true);
    let loaded = s.load(link, &script(&json!({"run": runs}), &json!([])), json!({}))?;

    let (token, from) = (StdCancellationToken::new(), s.here()?);
    let told = async {
        s.says(WAITING, from).await?;
        token.cancel();
        Ok(())
    };
    let first = run(&s, &loaded, "//p:told_first", "r", &token);
    futures::future::try_join(first, told).await?;

    let requests = Cell::new(0);
    for timed_out in [false, true] {
        s.got("heph stops it", Ok(json!({"timed_out": timed_out})));
        s.rounds(&TURNS, async |s, turns| {
            s.shut("asks")?;
            let id = format!("r{}", requests.replace(requests.get() + 1));
            let (token, from) = (StdCancellationToken::new(), s.here()?);
            let stops = async {
                s.says(GATE, from).await?;
                s.open("asks")?;
                match turns {
                    None => shelf.asked().await?,
                    Some(turns) => {
                        for _ in 0..turns {
                            tokio::task::yield_now().await;
                        }
                    }
                }
                stop(&token, timed_out);
                Ok(())
            };
            let asks = run(s, &loaded, "//p:asks", &id, &token);
            let both = futures::future::try_join(asks, stops);
            let r = tokio::time::timeout(PATIENCE, both).await;
            r.context("the plugin never hears of it")??;
            anyhow::ensure!(shelf.open() == 0, "heph is still at work on it");
            Ok(())
        })
        .await?;
    }
    drop(shelf);
    s.check(loaded).await
}

/// Calls that ask and are then dropped: heph stops its work on the question too.
/// When two runs ask at the same time, each gets its own answer.
///
/// A dropped run is not here: `the_programs_of_a_run_that_ends` in
/// `plugin-runtime` shows that it ends.
pub async fn assets_let_go(link: &dyn Link) -> anyhow::Result<()> {
    let mut s = Scenario::new("assets_let_go")?;
    let spec = json!({"addr": "//p:t", "driver": "d"});
    let end = json!({"reply": {}});
    let never = json!([{"asset": "never"}]);
    let runs = json!({
        "//p:one": [{"asset": "never"}, end],
        "//p:two": [{"asset": "held"}, end],
    });
    let script = script(&json!({"run": runs, "parse": never}), &never);
    let file = s.path("file");
    write(&file, "a", false)?;
    let says = [
        ("never".to_owned(), Says::Never),
        (
            "held".to_owned(),
            Says::Held(tree(file, &[("held", A, false)])),
        ),
    ];
    let shelf = shelf(&mut s, says.into(), false);
    let loaded = s.load(link, &script, json!({}))?;
    let d = of(&loaded, "d")?;

    let from = s.here()?;
    until(parse(d, &spec), shelf.asked()).await?;
    s.says(DROPPED, from).await?;
    shelf.idle().await;
    let from = s.here()?;
    until(reads(&loaded), shelf.asked()).await?;
    s.says(DROPPED, from).await?;
    shelf.idle().await;

    let live = StdCancellationToken::new();
    let (cancelled, asked, ended) = (StdCancellationToken::new(), Notify::new(), Notify::new());
    let one = async {
        run(&s, &loaded, "//p:one", "one", &cancelled).await?;
        ended.notify_one();
        Ok(())
    };
    let two = async {
        asked.notified().await;
        run(&s, &loaded, "//p:two", "two", &live).await
    };
    let heph = async {
        shelf.asked().await?;
        asked.notify_one();
        shelf.asked().await?;
        cancelled.cancel();
        ended.notified().await;
        shelf.hand_over.notify_one();
        Ok(())
    };
    let all = futures::future::try_join3(one, two, heph);
    let r = tokio::time::timeout(PATIENCE, all).await;
    r.context("one of the two never ends")??;
    drop(shelf);
    s.check(loaded).await
}
