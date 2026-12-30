//! What a plugin gets of the outputs of a target that it asks for.

use super::*;
use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
use hcore::hartifactcontent::{Content, Origin, WalkEntry, WalkEntryKind};
use hcore::hmemoizer::find;
use std::io::{self, Cursor, Read};
use std::sync::{PoisonError, Weak};

/// As heph's cache has it: an archive, and `guard` keeps it there.
pub(super) struct Cached {
    archive: Vec<u8>,
    at: Option<PathBuf>,
    /// heph has it in another form, so it is packed again for the plugin.
    packed: bool,
    /// Reading fails so where the archive ends.
    breaks: Option<fn() -> io::Error>,
    /// How long heph's cache says that it is.
    size: usize,
    _guard: Arc<()>,
}

struct Breaks(fn() -> io::Error);

impl Read for Breaks {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err((self.0)())
    }
}

impl Content for Cached {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        let archive = Cursor::new(self.archive.clone());
        Ok(match self.breaks {
            Some(why) => Box::new(archive.chain(Breaks(why))),
            None => Box::new(archive),
        })
    }

    fn ready_reader(&self) -> Option<Box<dyn Read>> {
        self.reader().ok()
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(TarWalker::new(self.reader()?)?))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok("cached".to_owned())
    }

    fn byte_size(&self) -> Option<u64> {
        u64::try_from(self.size).ok()
    }

    fn file_path(&self) -> Option<PathBuf> {
        self.at.clone()
    }

    fn origin(&self) -> Option<Origin> {
        (!self.packed).then(|| Origin::Cache {
            addr: "//a:asked".to_owned(),
            revision: "1".to_owned(),
            hashout: "cached".to_owned(),
        })
    }
}

/// As heph has a source file: its bytes are the file's, and only a walk knows where it belongs.
struct Source(&'static [u8]);

impl Content for Source {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        Ok(Box::new(self.0))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let entry = WalkEntry {
            path: "a/source".into(),
            kind: WalkEntryKind::File {
                data: self.reader()?,
                x: true,
                size: self.0.len() as u64,
            },
        };
        Ok(Box::new(std::iter::once(Ok(entry))))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok("source".to_owned())
    }

    fn byte_size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn file_path(&self) -> Option<PathBuf> {
        Some("/not/an/archive".into())
    }
}

fn archive(bytes: usize) -> Vec<u8> {
    let mut packer = TarPacker::new();
    packer.create_raw(vec![1; bytes], "a/big", false);
    let mut archive = Vec::new();
    packer.pack(&mut archive).expect("an archive");
    archive
}

fn cached(archive: Vec<u8>) -> (Cached, Weak<()>) {
    let guard = Arc::new(());
    let guarded = Arc::downgrade(&guard);
    let cached = Cached {
        size: archive.len(),
        archive,
        at: None,
        packed: false,
        breaks: None,
        _guard: guard,
    };
    (cached, guarded)
}

/// The same artifact twice: one that can only be read from its file, in `dir`, and one that can only
/// be read by asking heph for it, since the file that it names is not there.
pub(super) fn in_a_file(bytes: usize, dir: &Path) -> (Cached, Cached) {
    let bytes = archive(bytes);
    let at = dir.join("archive");
    std::fs::write(&at, &bytes).expect("the archive");
    let (mut by_path, _) = cached(vec![0; bytes.len()]);
    by_path.at = Some(at);
    let (mut by_open, _) = cached(bytes);
    by_open.at = Some(dir.join("nothing"));
    (by_path, by_open)
}

/// heph, that has built `outputs` for whoever asks first.
struct Builds {
    outputs: Mutex<EResult>,
    hears: Hears,
}

impl ProviderExecutor for Builds {
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        self.hears.note_dep(addr)
    }

    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        let outputs = std::mem::take(&mut *self.outputs.lock().expect("the outputs"));
        Box::pin(async { Ok(Arc::new(outputs)) })
    }

    fn query<'a>(
        &'a self,
        matcher: &'a Matcher,
        skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        self.hears.query(matcher, skip)
    }
}

/// A request for `addr`, whose provider finds `outputs` of any target.
pub(super) fn built(addr: &str, outputs: EResult) -> (GetRequest, Receiver<String>) {
    let (hears, heard) = channel();
    let executor = Arc::new(Builds {
        outputs: Mutex::new(outputs),
        hears: Hears(hears),
    });
    let request = GetRequest {
        executor,
        ..request(addr)
    };
    (request, heard)
}

pub(super) fn one(content: Cached) -> EResult {
    EResult {
        artifacts: vec![Arc::new(content)],
        support_artifacts: Vec::new(),
        artifacts_meta: Arc::new([ArtifactMeta::output("cached", "g")]),
    }
}

async fn gone(guarded: &Weak<()>) {
    let ends = tokio::time::timeout(LONG, async {
        while guarded.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    ends.await.expect("heph still keeps the artifact");
}

/// Out of a file, piece by piece, and packed: the same entries, each time that it is read. Only the one in a
/// file can be read from any place. Each has its group, and a support file is not an output. Nothing keeps them once the call has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_reads_the_outputs_of_a_target() {
    let provider = provider();
    let dir = tempfile::tempdir().expect("a directory");
    let at = dir.path().join("archive");
    let bytes = archive(200_000);
    std::fs::write(&at, &bytes).expect("the archive");
    let (streamed, streams) = cached(bytes);
    // Nothing of it can be read but the file.
    let (mut in_a_file, files) = cached(vec![0; 3]);
    in_a_file.at = Some(at);
    let (support, supports) = cached(archive(1));
    let outputs = EResult {
        artifacts: vec![
            Arc::new(Source(b"\x01\x02")),
            Arc::new(streamed),
            Arc::new(in_a_file),
        ],
        support_artifacts: vec![Arc::new(support)],
        artifacts_meta: Arc::new([
            ArtifactMeta::output("cached", "g"),
            ArtifactMeta::support("cached", "g"),
            ArtifactMeta::output("cached", "g"),
            ArtifactMeta::output("source", "s"),
        ]),
    };
    let (request, _heard) = built("//a:reads", outputs);
    let token = StdCancellationToken::new();
    let found = provider.get(request, &token).await.expect("a target");
    let meta = |hash: &str, group: &str, kind: &str| {
        format!("ArtifactMeta {{ hashout: {hash:?}, group: {group:?}, kind: {kind} }}")
    };
    let expected = [
        meta("source", "s", "Output") + " , a/source true 2 3",
        meta("cached", "g", "Output") + " 201728, a/big false 200000 200000",
        meta("cached", "g", "Output")
            + " 3, a/big false 200000 200000, and seekable, a/big false 200000 200000",
        meta("cached", "", "Support") + " 2048, a/big false 1 1",
    ];
    assert_eq!(says(&found), Some(&*expected.join("\n")));
    for guarded in [streams, files, supports] {
        gone(&guarded).await;
    }
}

/// Notes the thread that reads it.
struct Noted(Cached, Sender<String>);

impl Content for Noted {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or_default().to_owned();
        self.1.send(name)?;
        self.0.reader()
    }

    fn ready_reader(&self) -> Option<Box<dyn Read>> {
        self.reader().ok()
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        self.0.walk()
    }

    fn hashout(&self) -> anyhow::Result<String> {
        self.0.hashout()
    }

    fn byte_size(&self) -> Option<u64> {
        self.0.byte_size()
    }

    fn origin(&self) -> Option<Origin> {
        self.0.origin()
    }
}

/// A plugin reads the small results of thousands of targets in one build. Its own thread reads each of
/// them, and only a long archive has a thread of heph's.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_archive_is_read_without_a_thread_for_it() {
    let provider = provider();
    // At most one piece, or more: zeros after an archive's end are none of its entries. Of a thread that
    // the plugin's library started, heph's `std` knows no name.
    let lengths = [
        (1, 2048, ""),
        (60_000, 65_536, ""),
        (60_000, 65_537, "heph-artifact"),
    ];
    for (bytes, length, by) in lengths {
        let mut padded = archive(bytes);
        padded.resize(length, 0);
        let (content, guarded) = cached(padded);
        let (notes, threads) = channel();
        let mut outputs = one(cached(Vec::new()).0);
        outputs.artifacts = vec![Arc::new(Noted(content, notes))];
        let (request, _heard) = built("//a:reads", outputs);
        let token = StdCancellationToken::new();
        let found = provider.get(request, &token).await.expect("a target");
        let expected = format!(
            "ArtifactMeta {{ hashout: \"cached\", group: \"g\", kind: Output }} {length}, \
             a/big false {bytes} {bytes}"
        );
        assert_eq!(says(&found), Some(&*expected));
        let threads: Vec<String> = threads.try_iter().collect();
        assert!(
            !threads.is_empty() && threads.iter().all(|t| t == by),
            "{bytes}: {threads:?}"
        );
        gone(&guarded).await;
    }
}

/// The end is the end, however often a plugin asks, and also where nothing is before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_stays_at_its_end() {
    let provider = provider();
    for length in [0, 2048, 65_536, 65_537] {
        let (content, guarded) = cached(vec![0; length]);
        let (request, _heard) = built("//a:reads_past_the_end", one(content));
        let found = provider.get(request, &StdCancellationToken::new()).await;
        let expected = format!("{length}, and 0");
        assert_eq!(says(&found.expect("a target")), Some(&*expected));
        gone(&guarded).await;
    }
}

/// A short archive that heph's cache can't give without a wait, for something that only ends once the
/// plugin's other work goes on.
struct Waits(Cached, Mutex<Receiver<String>>);

impl Content for Waits {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        let heard = self.1.lock().unwrap_or_else(PoisonError::into_inner);
        let heard = heard.recv_timeout(LONG);
        anyhow::ensure!(heard.as_deref() == Ok("//a:ran"), "it heard {heard:?}");
        self.0.reader()
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        self.0.walk()
    }

    fn hashout(&self) -> anyhow::Result<String> {
        self.0.hashout()
    }

    fn byte_size(&self) -> Option<u64> {
        self.0.byte_size()
    }

    fn origin(&self) -> Option<Origin> {
        self.0.origin()
    }
}

/// heph never waits on the plugin's worker, which the plugin's runtime doesn't know to be waiting: what
/// it waits for may need that worker.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_waits_does_not_hold_the_plugins_worker() {
    let provider = provider();
    let (hears, heard) = channel();
    let (content, guarded) = cached(archive(1));
    let mut outputs = one(cached(Vec::new()).0);
    outputs.artifacts = vec![Arc::new(Waits(content, Mutex::new(heard)))];
    let executor = Arc::new(Builds {
        outputs: Mutex::new(outputs),
        hears: Hears(hears),
    });
    let request = GetRequest {
        executor,
        ..request("//a:reads_beside_a_task")
    };
    let found = provider.get(request, &StdCancellationToken::new()).await;
    let found = found.expect("a target");
    assert_eq!(says(&found), Some("a/big false 1 1"));
    gone(&guarded).await;
}

/// An archive that ends between two entries looks like a whole one with fewer, and one that is longer
/// than heph's cache says may never end. Neither is read as if it were the artifact.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_of_another_size_than_the_cache_says_is_an_error() {
    let provider = provider();
    // One entry without the archive's end is `cut` long.
    for (bytes, cut) in [(1, 1024), (199_680, 200_192)] {
        for (size, says) in [
            (cut + 1024, format!("{cut} bytes")),
            (cut - 512, format!("{} or more bytes", cut - 511)),
        ] {
            let mut archive = archive(bytes);
            archive.truncate(cut);
            let (mut content, guarded) = cached(archive);
            content.size = size;
            let (request, _heard) = built("//a:reads_past_the_end", one(content));
            let why = format!("{:#}", failure(&provider, request).await);
            let says = format!("{says}, and heph's cache says that it has {size}");
            assert!(why.contains(&says), "{why}");
            gone(&guarded).await;
        }
    }
}

/// Its cache panics as it is asked for it.
struct Panicking(Cached);

#[expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "a panic of heph's is what it is for"
)]
impl Content for Panicking {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        panic!("a bug in the cache")
    }

    fn ready_reader(&self) -> Option<Box<dyn Read>> {
        self.reader().ok()
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        self.0.walk()
    }

    fn hashout(&self) -> anyhow::Result<String> {
        self.0.hashout()
    }

    fn byte_size(&self) -> Option<u64> {
        self.0.byte_size()
    }

    fn origin(&self) -> Option<Origin> {
        self.0.origin()
    }
}

/// On the plugin's thread it goes no further than the call, and one on heph's own is not the end of the
/// archive.
#[tokio::test(flavor = "multi_thread")]
async fn a_panic_as_an_artifact_is_read_fails_the_call() {
    let provider = provider();
    for (bytes, says) in [
        (
            1,
            "heph panicked while it worked for a plugin: a bug in the cache",
        ),
        (200_000, "the reading stopped before the end"),
    ] {
        let mut outputs = one(cached(Vec::new()).0);
        outputs.artifacts = vec![Arc::new(Panicking(cached(archive(bytes)).0))];
        let (request, _heard) = built("//a:reads", outputs);
        let why = format!("{:#}", failure(&provider, request).await);
        assert!(why.ends_with(says), "{bytes}: {why}");
    }
}

/// heph keeps no copy of a source file: the file in the user's tree is the artifact. A plugin that is given
/// its path could write to it, and would take its bare bytes for an archive.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_read_in_place_has_no_path() {
    let root = hcore::fsutil::tempdir().expect("a workspace");
    let source = root.path().join("a/source");
    std::fs::create_dir(root.path().join("a")).expect("a package");
    std::fs::write(&source, b"\x01\x02").expect("a source");
    let engine = Engine::new(Config::for_tests(root.path())).expect("an engine");
    let addr = parse_addr("//@heph/fs:file@f=a/source").expect("an address");
    let (engine, all) = (Arc::new(engine), ResultOptions::default());
    let found = engine
        .clone()
        .result_addr(engine.new_state(), &addr, OutputMatcher::All, &all)
        .await;
    let found = found.expect("the source");
    let [artifact] = &found.artifacts[..] else {
        panic!("{} artifacts", found.artifacts.len());
    };
    // heph itself knows it, and reads it there.
    let Some(Origin::File { path, .. }) = artifact.origin() else {
        panic!("it is at {:?}", artifact.origin());
    };
    let real = |path: &Path| std::fs::canonicalize(path).expect("a file");
    assert_eq!(real(&path), real(&source));
    let outputs = EResult {
        artifacts: found.artifacts.clone(),
        support_artifacts: Vec::new(),
        artifacts_meta: found.artifacts_meta.clone(),
    };

    let (request, _heard) = built("//a:reads", outputs);
    let provider = provider();
    let read = provider.get(request, &StdCancellationToken::new()).await;
    let read = read.expect("a target");
    let read = says(&read).expect("what it read");
    // Neither the size of an archive nor a file to look around in, but the entry.
    assert!(read.ends_with(" , a/source false 2 3"), "{read}");
}

/// Paths cross as text. The plugin hears of none then, and not of another that is like it. The file is not
/// there, as a disk may refuse such a name.
#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_at_a_path_that_is_no_text_is_read_from_heph() {
    use std::os::unix::ffi::OsStrExt as _;
    let provider = provider();
    let token = StdCancellationToken::new();
    let read = async |at: Option<PathBuf>| {
        let (mut content, _) = cached(archive(200_000));
        content.at = at;
        let (request, _heard) = built("//a:reads", one(content));
        provider.get(request, &token).await
    };
    let dir = tempfile::tempdir().expect("a directory");
    let odd = dir.path().join(std::ffi::OsStr::from_bytes(b"odd\xff"));
    let (found, expected) = (read(Some(odd)).await, read(None).await);
    let expected = expected.expect("a target");
    assert!(says(&expected).is_some_and(|says| says.contains("200000 200000")));
    assert_eq!(says(&found.expect("a target")), says(&expected));
    // It would open the path if it had one.
    let there = read(Some(dir.path().join("text"))).await;
    assert!(there.is_err());
}

/// What a plugin fails with that reads one whole entry of an artifact, and then heph's reading fails.
async fn failed_read(
    (packed, length): (bool, usize),
    breaks: fn() -> io::Error,
    token: &StdCancellationToken,
) -> anyhow::Error {
    let provider = provider();
    let mut bytes = archive(length);
    bytes.truncate(bytes.len() - 1024);
    let (mut content, guarded) = cached(bytes);
    content.packed = packed;
    content.breaks = Some(breaks);
    let (request, _heard) = built("//a:reads", one(content));
    let why = failure_under(&provider, request, token).await;
    gone(&guarded).await;
    why
}

/// Whether the archive is packed for the plugin, and how much is in it: a short one that isn't packed is
/// read by the call itself.
const WAYS: [(bool, usize); 3] = [(false, 200_000), (true, 200_000), (false, 1000)];

/// heph's cancel is not a failure of the target, however it was read.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_is_cancelled_says_so() {
    let token = StdCancellationToken::new();
    token.cancel();
    for way in WAYS {
        let why = failed_read(way, || io::Error::other(CancelledError), &token).await;
        assert!(is_cancelled(&why), "{way:?}: {why:#}");
        assert!(find_diagnostic(&why).is_none(), "{why:#}");
    }
}

/// With its path, also where one `io::Error` is inside of another.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_is_in_a_cycle_says_so() {
    fn ring() -> Vec<Addr> {
        let ring = ["//a:reads", "//a:asked", "//a:reads"].map(parse_addr);
        ring.map(|addr| addr.expect("an address")).into()
    }
    for way in WAYS {
        let breaks = || io::Error::other(io::Error::other(CycleError { path: ring() }));
        let why = failed_read(way, breaks, &StdCancellationToken::new()).await;
        let cycle = find::<CycleError>(&why);
        let path = cycle.map(|cycle| cycle.path.clone());
        assert_eq!(path, Some(ring()), "{way:?}: {why:#}");
        assert!(find_diagnostic(&why).is_none(), "{why:#}");
    }
}

/// What came before the failure is not all there is.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_error_is_not_eof() {
    let breaks = || io::Error::other("the disk went away");
    for way in WAYS.into_iter().filter(|(packed, _)| !packed) {
        let why = failed_read(way, breaks, &StdCancellationToken::new()).await;
        // In words, since it came through an `io::Error`.
        let why = format!("{why:#}");
        let blames = "plugin `fixture`: host callback `read` failed: reading an artifact: ";
        assert!(why.contains(blames), "{way:?}: {why}");
        assert!(why.ends_with("the disk went away"), "{way:?}: {why}");
    }
}

/// The plugin has only a reader, and heph keeps the artifact until that is gone too.
#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_is_kept_until_its_reader_is_dropped() {
    let provider = provider();
    let (content, guarded) = cached(archive(1 << 20));
    let (request, heard) = built("//a:holds_a_reader", one(content));
    let token = StdCancellationToken::new();
    let mut call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:holds"));
    assert_eq!(guarded.strong_count(), 1);
    token.cancel();
    // This passes it on. The call goes on after it.
    assert!(futures::poll!(&mut call).is_pending());
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:let_go"));
    gone(&guarded).await;
}

/// The plugin has not let go of it, and has nothing left that could.
#[tokio::test(flavor = "multi_thread")]
async fn an_artifact_is_let_go_with_the_call() {
    let provider = provider();
    let (content, guarded) = cached(archive(1));
    let (request, heard) = built("//a:holds", one(content));
    let token = StdCancellationToken::new();
    let call = provider.get(request, &token);
    assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("//a:holds"));
    assert_eq!(guarded.strong_count(), 1);
    drop(call);
    gone(&guarded).await;
}
