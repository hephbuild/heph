//! What a plugin gets of the outputs of a target that it asks for.

use super::*;
use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
use hcore::hartifactcontent::{Content, Origin, WalkEntry, WalkEntryKind};
use hcore::hmemoizer::find;
use std::io::{self, Cursor, Read};
use std::sync::Weak;

/// As heph's cache has it: an archive, and `guard` keeps it there.
pub(super) struct Cached {
    archive: Vec<u8>,
    at: Option<PathBuf>,
    /// heph has it in another form, so it is packed again for the plugin.
    packed: bool,
    /// Reading fails so where the archive ends.
    breaks: Option<fn() -> io::Error>,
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

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(TarWalker::new(self.reader()?)?))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok("cached".to_owned())
    }

    fn byte_size(&self) -> Option<u64> {
        u64::try_from(self.archive.len()).ok()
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
    packed: bool,
    breaks: fn() -> io::Error,
    token: &StdCancellationToken,
) -> anyhow::Error {
    let provider = provider();
    let mut bytes = archive(200_000);
    bytes.truncate(bytes.len() - 1024);
    let (mut content, guarded) = cached(bytes);
    content.packed = packed;
    content.breaks = Some(breaks);
    let (request, _heard) = built("//a:reads", one(content));
    let why = failure_under(&provider, request, token).await;
    gone(&guarded).await;
    why
}

/// heph's cancel is not a failure of the target, however it was read.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_is_cancelled_says_so() {
    let token = StdCancellationToken::new();
    token.cancel();
    for packed in [false, true] {
        let why = failed_read(packed, || io::Error::other(CancelledError), &token).await;
        assert!(is_cancelled(&why), "packed: {packed}: {why:#}");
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
    for packed in [false, true] {
        let breaks = || io::Error::other(io::Error::other(CycleError { path: ring() }));
        let why = failed_read(packed, breaks, &StdCancellationToken::new()).await;
        let cycle = find::<CycleError>(&why);
        let path = cycle.map(|cycle| cycle.path.clone());
        assert_eq!(path, Some(ring()), "packed: {packed}: {why:#}");
        assert!(find_diagnostic(&why).is_none(), "{why:#}");
    }
}

/// What came before the failure is not all there is.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_error_is_not_eof() {
    let breaks = || io::Error::other("the disk went away");
    let why = failed_read(false, breaks, &StdCancellationToken::new()).await;
    // In words, since it came through an `io::Error`.
    let why = format!("{why:#}");
    let blames = "plugin `fixture`: host callback `read` failed: reading an artifact: ";
    assert!(why.contains(blames), "{why}");
    assert!(why.ends_with("the disk went away"), "{why}");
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
