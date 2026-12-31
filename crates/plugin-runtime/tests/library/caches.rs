//! A plugin's cache backend, through heph's own traits. The backend is `fixture/cache.rs`.

use super::*;
use hplugin::cache_backend::{
    BackendContext, BackendFailure, CacheBackend, CacheBackendFactory, FailureKind, OpenRequest,
};
use hplugin::credential::Material;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The tests put this in every part of an address or a setting that may hold a password.
const SECRET: &str = "hunter2";

/// The size of a file that takes hours to read: 1 TiB.
const VAST: u64 = 1 << 40;

/// heph's side of a cache, which counts how often it is asked.
#[derive(Default)]
struct Keeper(AtomicUsize);

#[async_trait::async_trait]
impl BackendContext for Keeper {
    async fn material(&self) -> anyhow::Result<Material> {
        let asked = self.0.fetch_add(1, Ordering::SeqCst);
        if asked == 2 {
            return Err(BackendFailure::skip(anyhow::anyhow!("it lapsed")));
        }
        Ok(Material {
            fields: [("token".to_owned(), format!("token {asked}"))].into(),
            ..Material::default()
        })
    }
}

fn backend() -> Arc<dyn CacheBackendFactory> {
    let backends = loaded("caches").expect("a plugin").cache_backends;
    let [backend] = <[_; 1]>::try_from(backends).ok().expect("one backend");
    backend
}

fn asks(options: &[(&str, &str)]) -> OpenRequest {
    let options = options.iter().map(|&(k, v)| (k.to_owned(), v.to_owned()));
    OpenRequest {
        uri: format!("toy://user:{SECRET}@bucket/p?sig={SECRET}"),
        concurrency: 4,
        options: options.collect(),
        cache_env_prefix: "HEPH_CACHE_X_".to_owned(),
        env: vec![("TOKEN".to_owned(), SECRET.to_owned())],
        credentialed: true,
    }
}

async fn open(keeper: &Arc<Keeper>, options: &[(&str, &str)]) -> Arc<dyn CacheBackend> {
    let opened = backend().open(keeper.clone(), asks(options)).await;
    opened.expect("a cache").backend
}

/// Each op works, and an empty object is not the same as a missing one.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_out_of_a_library_keeps_objects() {
    let decl = backend().declaration();
    assert_eq!(
        (&*decl.schemes, &*decl.kind_label),
        (&["toy".into()][..], "toy")
    );

    let cache = open(&Arc::default(), &[]).await;
    let dir = tempfile::tempdir().expect("a directory");
    let (src, dest) = (dir.path().join("src"), dir.path().join("dest"));
    std::fs::write(&src, "an object").expect("the object");
    cache.put_from_file("a/big", &src).await.expect("stored");
    cache.write_small("a/b/none", b"").await.expect("stored");
    for (key, size) in [("a/big", Some(9)), ("a/b/none", Some(0)), ("a/x", None)] {
        std::fs::write(&dest, "").expect("the file");
        assert_eq!(cache.get_to_file(key, &dest).await.expect(key), size);
        assert_eq!(
            std::fs::read(&dest).expect("it").len() as u64,
            size.unwrap_or(0)
        );
        assert_eq!(cache.exists(key).await.expect(key), size.is_some());
        let small = cache.read_small(key).await.expect(key);
        assert_eq!(small.map(|small| small.len() as u64), size);
    }
    let mut names = cache.list_names("a").await.expect("the names");
    names.sort();
    assert_eq!(names, ["big", "none"]);
}

/// A remote cache mostly waits for the network. With a runtime for each open cache, or with a thread for
/// each core, most threads would do nothing.
#[tokio::test(flavor = "multi_thread")]
async fn caches_share_a_few_threads() {
    let keeper = Arc::default();
    let caches = futures::future::join_all((0..8).map(|_| open(&keeper, &[]))).await;
    let asked = caches.iter().flat_map(|cache| [cache; 4]);
    let asked = asked.map(|cache| cache.read_small("thread"));
    let said = futures::future::try_join_all(asked).await.expect("threads");
    let said = said.into_iter().map(|said| said.expect("its thread"));
    let threads: HashSet<_> = said.map(|said| String::from_utf8(said).unwrap()).collect();
    let of_one = |said: &String| said.starts_with("heph-plugin-backend 4 ThreadId(");
    assert!(
        threads.iter().all(of_one) && threads.len() <= 4,
        "{threads:?}"
    );
}

/// Each op asks for the material again. An error that heph answers with comes back with its kind and text.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_asks_for_its_material_each_time() {
    let keeper = Arc::<Keeper>::default();
    let cache = open(&keeper, &[]).await;
    for token in ["token 0", "token 1"] {
        let read = cache.read_small("material").await.expect("the material");
        assert_eq!(read.as_deref(), Some(token.as_bytes()));
    }
    let why = cache.exists("material").await.expect_err("it lapsed");
    assert_eq!(BackendFailure::kind_of(&why), FailureKind::Skip, "{why:?}");
    assert!(format!("{why:#}").contains("it lapsed"), "{why:#}");
    drop(cache);
    let kept = Arc::strong_count(&keeper);
    assert_eq!(kept, 1, "nobody holds heph's side of a closed cache");
}

/// The error comes from a credential source, which belongs to another plugin, so it can hold a secret. It
/// has its own field in this reply, apart from the errors that a call fails with, so it needs its own
/// redaction. The backend still learns the kind of the failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_backend_does_not_hear_a_secret_in_the_error_of_its_material() {
    const HELD: &str = "material-secret-0123456789";
    struct Lapsed;
    #[async_trait::async_trait]
    impl BackendContext for Lapsed {
        async fn material(&self) -> anyhow::Result<Material> {
            let why = anyhow::anyhow!("{HELD} has expired");
            Err(BackendFailure::skip(why))
        }
    }
    logs::add_log_redaction("caches", [HELD]);
    let opened = backend().open(Arc::new(Lapsed), asks(&[])).await;
    let cache = opened.expect("a cache").backend;
    let why = cache.read_small("material").await.expect_err("it lapsed");
    assert_eq!(BackendFailure::kind_of(&why), FailureKind::Skip, "{why:?}");
    let why = format!("{why:#}");
    assert!(!why.contains(HELD), "{why}");
    assert!(why.contains("[redacted] has expired"), "{why}");
}

/// Once a cache is closed, the plugin cannot reach its credential, even if the plugin has kept the
/// context. This also holds while something in heph still holds heph's side, as this test does.
#[tokio::test(flavor = "multi_thread")]
async fn a_context_asked_after_the_close_gives_nothing() {
    let (backend, keeper) = (backend(), Arc::<Keeper>::default());
    let open = async |keeper: &Arc<Keeper>, options: &[(&str, &str)]| {
        let opened = backend.open(keeper.clone(), asks(options)).await;
        opened.expect("a cache").backend
    };
    let closes = open(&keeper, &[("opens", "keeps")]).await;
    let other = open(&Arc::default(), &[]).await;
    let kept = async || other.read_small("material_of_the_kept").await;

    let read = kept().await.expect("the cache is open");
    assert_eq!(read.as_deref(), Some(&b"token 0"[..]));
    drop(closes);
    let refused = async |asked: usize| {
        let why = kept().await.map(drop).expect_err("the cache is closed");
        let why = format!("{why:#}");
        let after = "a cache backend's context was used after its cache was closed";
        assert!(why.contains(after), "{why}");
        let so_far = keeper.0.load(Ordering::SeqCst);
        assert_eq!(so_far, asked, "heph's side was asked for a closed cache");
    };
    refused(1).await;

    // A cache that failed to open counts as closed.
    let fails = backend.open(keeper.clone(), asks(&[("opens", "keeps_and_fails")]));
    fails.await.map(drop).expect_err("it does not open");
    refused(1).await;
}

/// A backend that says `cancelled` has failed, unless heph itself gave it that answer. heph does so when
/// the user ends the sign-in that the backend's material needs. This holds for each op and for the opening.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_is_hephs_only_if_heph_said_it() {
    /// heph's side of a cache whose user ends each sign-in.
    #[derive(Default)]
    struct SignIn(AtomicUsize);
    #[async_trait::async_trait]
    impl BackendContext for SignIn {
        async fn material(&self) -> anyhow::Result<Material> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let ended = anyhow::Error::new(CancelledError);
            Err(ended.context("waiting for the sign-in"))
        }
    }
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    let user = Arc::new(SignIn::default());
    let opened = backend().open(user.clone(), asks(&[])).await;
    let cache = opened.expect("a cache").backend;
    // After `material`, the backend gives up by itself again. heph's answer to an earlier call must not
    // count for a later one.
    for (key, kind, stopped) in [
        ("gives_up", FailureKind::Other, false),
        ("material", FailureKind::Other, true),
        ("gives_up", FailureKind::Other, false),
        ("gives_up_auth", FailureKind::Auth, false),
    ] {
        let asked = user.0.load(Ordering::SeqCst);
        std::fs::write(&file, "an object").expect("the file");
        let ends = [
            cache.put_from_file(key, &file).await.err(),
            cache.get_to_file(key, &file).await.err(),
            cache.read_small(key).await.err(),
            cache.write_small(key, b"").await.err(),
            cache.exists(key).await.err(),
            cache.list_names(key).await.err(),
        ];
        for (op, why) in ends.into_iter().enumerate() {
            let why = why.expect(key);
            assert_eq!(is_cancelled(&why), stopped, "{key}, op {op}: {why:?}");
            assert_eq!(BackendFailure::kind_of(&why), kind, "{key}, op {op}");
            assert!(format!("{why:#}").contains("cancelled"), "{why:#}");
        }
        let asked = user.0.load(Ordering::SeqCst) - asked;
        assert_eq!(asked, if stopped { 6 } else { 0 });
    }
    for (opens, stopped) in [("gives_up", false), ("asks", true)] {
        let request = asks(&[("opens", opens)]);
        let opened = backend().open(user.clone(), request).await;
        let why = opened.expect_err(opens);
        assert_eq!(is_cancelled(&why), stopped, "{opens}: {why:?}");
    }
}

/// No part of an object stays, whatever ends the call: a failure, a panic, a reported size that is not
/// the size of the file, or heph, which drops the call.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_leaves_no_file() {
    let cache = open(&Arc::default(), &[]).await;
    let dir = tempfile::tempdir().expect("a directory");
    let dest = dir.path().join("dest");
    for (key, kind, says) in [
        ("fails", FailureKind::Other, "the store is away"),
        ("auth", FailureKind::Auth, "403"),
        ("panics", FailureKind::Other, "a panic in a call"),
        (
            "lies",
            FailureKind::Other,
            "plugin `caches` says that it wrote 5 bytes, and the file has 4",
        ),
    ] {
        std::fs::write(&dest, "").expect("the file");
        let why = cache.get_to_file(key, &dest).await.expect_err(key);
        assert_eq!(BackendFailure::kind_of(&why), kind, "{why:?}");
        assert!(format!("{why:#}").contains(says), "{why:#}");
        assert!(!dest.exists(), "{key}");
    }
    std::fs::write(&dest, "").expect("the file");
    let never = cache.get_to_file("never", &dest);
    let waited = tokio::time::timeout(Duration::from_millis(200), never).await;
    assert!(waited.is_err() && !dest.exists());
    cache.exists("fails").await.expect_err("it fails");
    assert!(!cache.exists("a").await.expect("it goes on"));
}

/// The plugin hears that heph has dropped a write. Only the backend can clean up the part of the object
/// that it has stored by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_is_an_error_and_a_dropped_one_ends() {
    // An address that no other test uses, so that the count of dropped writes is this test's.
    let mut request = asks(&[]);
    request.uri = "toy://dropped/".to_owned();
    let opened = backend().open(Arc::<Keeper>::default(), request).await;
    let cache = opened.expect("a cache").backend;
    let dir = tempfile::tempdir().expect("a directory");
    let src = dir.path().join("src");
    std::fs::write(&src, "an object").expect("the object");
    for (key, kind, says) in [
        ("fails", FailureKind::Other, "the store is away"),
        ("auth", FailureKind::Auth, "403"),
        ("panics", FailureKind::Other, "a panic in a call"),
    ] {
        let big = cache.put_from_file(key, &src).await.expect_err(key);
        let small = cache.write_small(key, b"an object").await.expect_err(key);
        for why in [big, small] {
            assert_eq!(BackendFailure::kind_of(&why), kind, "{why:?}");
            assert!(format!("{why:#}").contains(says), "{why:#}");
        }
    }
    let short = Duration::from_millis(200);
    let big = tokio::time::timeout(short, cache.put_from_file("never", &src)).await;
    let small = tokio::time::timeout(short, cache.write_small("never", b"an object")).await;
    assert!(big.is_err() && small.is_err());
    let both_ended = async {
        while cache.read_small("let_go").await.expect("the count") != Some(b"xx".to_vec()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let both_ended = tokio::time::timeout(LONG, both_ended).await;
    both_ended.expect("the plugin's futures are dropped");
    assert!(src.exists(), "the file is heph's");
}

/// The address, options, variables and material of this cache all have [`SECRET`] in them. heph drops each
/// call in the middle, and the backend also reports a size that is not the size of the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_is_cut_off_shows_no_secret() {
    struct Secret;
    #[async_trait::async_trait]
    impl BackendContext for Secret {
        async fn material(&self) -> anyhow::Result<Material> {
            Ok(Material {
                fields: [("token".to_owned(), SECRET.to_owned())].into(),
                ..Material::default()
            })
        }
    }
    listen();
    let short = Duration::from_millis(100);
    let request = |opens| asks(&[("opens", opens), ("endpoint", SECRET)]);
    let backend = backend();
    let held = backend.open(Arc::new(Secret), request("holds"));
    let held = tokio::time::timeout(short, held).await;
    held.expect_err("it never opens");
    let opened = backend.open(Arc::new(Secret), request(""));
    let opened = opened.await.expect("a cache");
    let mut shown = format!("{:?} {opened:?}", request(""));
    let cache = opened.backend;
    let read = cache.read_small("material").await.expect("the material");
    assert_eq!(read.as_deref(), Some(SECRET.as_bytes()), "it has it");

    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "an object").expect("the file");
    macro_rules! cut_off {
        ($($call:expr),*) => {$(
            assert!(tokio::time::timeout(short, $call).await.is_err());
        )*};
    }
    cut_off!(
        cache.put_from_file("holds", &file),
        cache.get_to_file("holds", &file),
        cache.read_small("holds"),
        cache.write_small("holds", b""),
        cache.exists("holds"),
        cache.list_names("holds")
    );
    std::fs::write(&file, "").expect("the file");
    let why = cache.get_to_file("lies", &file).await.expect_err("a lie");
    shown.push_str(&format!("{why:?} {why:#}"));
    assert!(shown.contains("it wrote 5 bytes"), "{shown}");
    drop(cache);

    let fields = FIELDS.lock().expect("the fields").clone();
    for text in fields.iter().chain([&shown]) {
        assert!(!text.contains(SECRET), "{text}");
    }
}

/// An object crosses as the path of its file, and heph never opens the file. To open the pipe here would
/// block forever. The size comes from the metadata: the second file is too big to read.
#[test]
fn heph_does_not_open_an_objects_file() {
    let (done, waits) = channel();
    // On a thread, so that a call that hangs fails the test. The thread ends with this process.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        runtime.block_on(async {
            let cache = open(&Arc::default(), &[]).await;
            let dir = tempfile::tempdir().expect("a directory");
            let pipe = dir.path().join("pipe");
            let made = Command::new("mkfifo").arg(&pipe).status();
            assert!(made.expect("mkfifo").success());
            cache.put_from_file("sized", &pipe).await.expect("stored");
            let size = cache.get_to_file("sized", &pipe).await;
            assert_eq!(size.expect("an answer"), Some(0));
            assert!(pipe.exists());

            let vast = dir.path().join("vast");
            let file = std::fs::File::create(&vast).expect("the file");
            file.set_len(VAST).expect("a file of holes");
            cache.put_from_file("sized", &vast).await.expect("stored");
            let small = cache.read_small("sized").await.expect("the size");
            assert_eq!(small, Some(VAST.to_string().into_bytes()));
            let size = cache.get_to_file("sized", &vast).await;
            assert_eq!(size.expect("an answer"), Some(VAST));
        });
        done.send(()).expect("the test waits");
    });
    waits.recv_timeout(LONG).expect("nobody opens the file");
}

/// All plugins of a library share the wide runtime, so other tests of this process may start it. The test
/// below therefore runs in its own process.
#[test]
fn a_plugin_of_backends_does_not_start_the_wide_runtime() {
    let test = "caches::over_a_whole_life_the_wide_runtime_never_starts";
    let exe = std::env::current_exe().expect("this test's path");
    let ran = Command::new(exe)
        .args(["--exact", test, "--ignored", "--nocapture"])
        .output()
        .expect("running one test");
    let out = String::from_utf8_lossy(&ran.stdout);
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{out}{said}");
    assert!(out.contains("1 passed"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "the test above runs it, in a process of its own"]
async fn over_a_whole_life_the_wide_runtime_never_starts() {
    listen();
    let started = || {
        let lines = lines("plugin_sdk::serve::runtime").into_iter();
        let lines = lines.filter(|(_, _, line)| line.starts_with("the plugin's runtime starts"));
        lines.count()
    };

    let cache = open(&Arc::default(), &[("closes", "panics")]).await;
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "an object").expect("the object");
    cache.put_from_file("a/b", &file).await.expect("stored");
    cache.write_small("a/c", b"").await.expect("stored");
    cache.get_to_file("a/b", &file).await.expect("an answer");
    cache.read_small("material").await.expect("the material");
    cache.list_names("a").await.expect("the names");
    for key in ["fails", "panics"] {
        cache.exists(key).await.expect_err(key);
    }
    let never = tokio::time::timeout(Duration::from_millis(50), cache.exists("never"));
    never.await.expect_err("it never ends");
    // The plugin goes with its last cache.
    drop(cache);
    loaded("fails").expect_err("no plugin");
    assert_eq!(started(), 0);

    // The runtime logs a line when it starts, and the count sees it. The line comes only here, so the
    // close above did not start the runtime either.
    get(&provider(), "//a:thread").await.expect("a target");
    assert_eq!(started(), 1);
}

/// The error names the backend, and shows only the scheme of the address. A panic while a cache closes
/// becomes a line in heph's log, and the plugin goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_that_does_not_open_or_close_says_why() {
    listen();
    for (opens, says) in [("fails", "no such store"), ("panics", "a panic in open")] {
        let backend = backend();
        let opened = backend.open(Arc::<Keeper>::default(), asks(&[("opens", opens)]));
        let why = opened.await.expect_err(opens);
        let shown = format!("{why:?} {why:#}");
        let opening = "cache backend `caches` opening a `toy://` cache";
        assert!(shown.contains(opening) && shown.contains(says), "{shown}");
        assert!(!shown.contains(SECRET), "{shown}");
    }
    // Nothing waits for the close, so the line comes only if the plugin is still there for it.
    let backend = backend();
    let asks = asks(&[("closes", "panics")]);
    let opened = backend.open(Arc::<Keeper>::default(), asks).await;
    drop(opened.expect("a cache"));
    let closed = || {
        let shown = lines("plugin_sdk::serve::runtime");
        shown.iter().any(|(level, _, line)| {
            *level == Level::WARN && line.contains("a panic in close") && !line.contains(SECRET)
        })
    };
    let said = async {
        while !closed() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let said = tokio::time::timeout(LONG, said).await;
    said.expect("a line of the panic");
    open(&Arc::default(), &[]).await;
}

/// The client of a store may flush as it is dropped. heph has only one thread here, and it closes the
/// cache. If that thread waited, nothing would let the flush go on or answer what the flush asks.
#[tokio::test]
async fn heph_does_not_wait_for_a_cache_that_flushes_as_it_closes() {
    let dir = tempfile::tempdir().expect("a directory");
    let backend = backend();
    for (how, says) in [
        ("waits", "begun, done"),
        ("asks", "context was used after its cache was closed, done"),
    ] {
        let file = dir.path().join(how);
        std::fs::write(&file, "").expect("the file");
        let asks = asks(&[("closes", &format!("{how}:{}", file.display()))]);
        let opened = backend.open(Arc::<Keeper>::default(), asks).await;
        drop(opened.expect("a cache"));
        let begun = std::fs::read_to_string(&file).expect("the file");
        assert!(!begun.contains("done"), "heph waited: {begun}");
        std::fs::write(file.with_extension("over"), "").expect("it goes on");
        let flushed = || std::fs::read_to_string(&file).expect("the file");
        let done = async {
            while !flushed().ends_with("done") {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let done = tokio::time::timeout(LONG, done).await;
        done.unwrap_or_else(|_| panic!("it hangs: {}", flushed()));
        assert!(flushed().contains(says), "{}", flushed());
    }
}

/// A plugin may write its last data in a `Drop` that still runs as heph ends. heph waits for it.
#[test]
fn what_a_cache_flushes_as_heph_ends_is_there() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "").expect("the file");
    let ran = ends_with_a_flush("slowly", &file).output();
    let ran = ran.expect("running one test");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(ran.status.success() && out.contains("1 passed"), "{out}");
    let flushed = std::fs::read_to_string(&file).expect("the file");
    assert_eq!(flushed, "begun, done");
    // The flush takes half a second, which is too short for heph to report.
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(!said.contains(WAITS), "{said}");
}

/// The user learns why heph does not end, and how to end it.
#[test]
fn heph_says_that_it_waits_for_a_drop_that_hangs() {
    use std::io::BufRead as _;
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "").expect("the file");
    let heph = ends_with_a_flush("waits", &file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut heph = heph.expect("running one test");
    let said = std::io::BufReader::new(heph.stderr.take().expect("piped"));
    let said = said.lines().map_while(Result::ok);
    let said = said.into_iter().find(|line| line.contains(WAITS));
    let flushed = std::fs::read_to_string(&file).expect("the file");
    std::fs::write(file.with_extension("over"), "").expect("it goes on");
    assert!(heph.wait().expect("its end").success());
    said.expect("a line before the end");
    assert_eq!(flushed, "begun", "said while it hung");
}

const WAITS: &str = "waiting for plugins to finish, up to 10s each; press Ctrl-C to exit now";

/// The variable that tells [`a_heph_that_ends_with_a_flush`] how to close its cache. Without it that test
/// does nothing.
const CLOSES: &str = "PLUGIN_RUNTIME_TEST_CLOSES";

/// Runs [`a_heph_that_ends_with_a_flush`] alone, in its own process.
fn ends_with_a_flush(how: &str, file: &std::path::Path) -> Command {
    let mut heph = Command::new(std::env::current_exe().expect("this test's path"));
    heph.args(["--exact", "caches::a_heph_that_ends_with_a_flush"])
        .env(CLOSES, format!("{how}:{}", file.display()));
    heph
}

/// The tests above run this in a process that ends right after it.
#[tokio::test]
async fn a_heph_that_ends_with_a_flush() {
    if let Ok(closes) = std::env::var(CLOSES) {
        let log = tracing_subscriber::fmt().with_writer(std::io::stderr);
        log.init();
        open(&Arc::default(), &[("closes", &closes)]).await;
        // `main` ends with the same call.
        hcore::shutdown::say_if_exit_waits();
    }
}
