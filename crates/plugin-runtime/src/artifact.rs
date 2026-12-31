//! What a target produced, as a plugin reads it: always a tar archive with paths from the workspace
//! root. What heph has in another form is packed while it is read.

use crate::call::{Stops, at_once};
use anyhow::Context as _;
use hcore::hartifactcontent::tar::pack_entries;
use hcore::hartifactcontent::{Content, Origin};
use hplugin::eresult::EResult;
use hplugin::error::{CancelledError, CycleError};
use plugin_abi::op::Encoded;
use plugin_abi::protocol::ops::{artifact, reader};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Bytes, Cx, Refs};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::mpsc;

/// How much of an archive one answer has. Beside it, one more piece is ready and one is being made.
const PIECE: usize = 64 * 1024;

/// The answer to `executor.result`. Only the plugin's objects keep the contents, and the guards that
/// keep their bytes in heph's cache. `stops` are those of the call that asks for the result.
pub(crate) fn result_reply(
    result: &EResult,
    stops: &Stops,
    cx: &Cx,
) -> anyhow::Result<(Encoded<pb::ResultReply>, Refs)> {
    let groups = result.output_groups(|_| true)?;
    let infos = |contents: &[Arc<dyn Content>]| contents.iter().map(|c| Info::of(&**c)).collect();
    let outputs: Vec<Info> = infos(&result.artifacts);
    let support: Vec<Info> = infos(&result.support_artifacts);
    let mut refs = Refs::default();
    let mut lend = |content: &Arc<dyn Content>| {
        let lent = Arc::new(Artifact(content.clone(), stops.clone()));
        refs.push(
            cx.line()
                .serve(move |arrived| artifact::route(&lent, arrived)),
        )
    };
    let artifacts = result.artifacts.iter().zip(&outputs).zip(groups);
    let artifacts = artifacts.map(|((content, info), group)| info.view(lend(content), group));
    let artifacts = artifacts.collect();
    let support_artifacts = result.support_artifacts.iter().zip(&support);
    let support_artifacts = support_artifacts.map(|(content, info)| info.view(lend(content), ""));
    let reply = pb::ResultReplyView {
        artifacts,
        support_artifacts: support_artifacts.collect(),
        ..Default::default()
    };
    Ok((Encoded::of(reply, cx.terms())?, refs))
}

/// What a plugin is told of an artifact.
struct Info {
    /// `None`: heph has none.
    hashout: Option<String>,
    byte_size: Option<u64>,
    path: Option<String>,
}

impl Info {
    fn of(content: &dyn Content) -> Self {
        let hashout = content.hashout().ok().filter(|hash| !hash.is_empty());
        if !is_archive(content) {
            return Self {
                hashout,
                byte_size: None,
                path: None,
            };
        }
        let path = content
            .file_path()
            .and_then(|path| path.to_str().map(str::to_owned));
        Self {
            hashout,
            byte_size: content.byte_size(),
            path,
        }
    }

    fn view<'a>(&'a self, artifact: u32, group: &'a str) -> pb::ArtifactInfoView<'a> {
        pb::ArtifactInfoView {
            artifact: Some(artifact),
            hashout: self.hashout.as_deref(),
            byte_size: self.byte_size,
            path: self.path.as_deref(),
            group: Some(group),
            ..Default::default()
        }
    }
}

/// Whether the content's own bytes are the archive, as heph's cache has it. The bytes of a source file
/// are the file's, and the size of a view is the size of the content under it.
fn is_archive(content: &dyn Content) -> bool {
    matches!(content.origin(), Some(Origin::Cache { .. }))
}

/// An artifact that a plugin holds, and with it the cache's read guard. Only this and a [`Reader`] that
/// has not come to the end keep that guard for the plugin.
struct Artifact(Arc<dyn Content>, Stops);

impl artifact::Artifact for Artifact {
    async fn open(
        &self,
        _: pb::ArtifactOpenRequest,
        cx: Cx,
    ) -> anyhow::Result<(pb::ArtifactOpenReply, Refs)> {
        let reader = Arc::new(Reader::start(self.0.clone(), self.1.clone())?);
        let own = cx
            .line()
            .serve(move |arrived| reader::route(&reader, arrived));
        let mut refs = Refs::default();
        let reply = pb::ArtifactOpenReply {
            reader: Some(refs.push(own)),
            ..Default::default()
        };
        Ok((reply, refs))
    }
}

/// A piece of the archive. An empty one is its end.
type Piece = anyhow::Result<Bytes>;

/// One reading of an artifact. A long one has its own thread, because a content's reader stays on the
/// thread that opened it. The thread ends when nobody wants the next piece.
struct Reader(Mutex<Reading>, Stops);

enum Reading {
    /// All of it is one piece, read as the reader was opened.
    Whole(Piece),
    Goes(mpsc::Receiver<Piece>),
    Ended,
    /// It has failed, a call waits for its next piece, or such a call was dropped.
    Broken,
}

impl Reader {
    fn start(content: Arc<dyn Content>, stops: Stops) -> anyhow::Result<Self> {
        let whole = at_once(|| read_now(&*content)).unwrap_or_else(|why| Some(Err(why)));
        if let Some(whole) = whole {
            let whole = Reading::Whole(whole.map_err(shown));
            return Ok(Self(Mutex::new(whole), stops));
        }
        let (to, pieces) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("heph-artifact".to_owned())
            .spawn(move || {
                let read = read(&*content, Pieces::new(&to));
                // Before the end is sent: a plugin that sees the end can rely on this reading
                // holding the content no more.
                drop(content);
                // It fails when nobody reads any more.
                let _unheard = to.blocking_send(read.map(|()| Bytes::default()).map_err(shown));
            })
            .context("starting to read an artifact")?;
        Ok(Self(Mutex::new(Reading::Goes(pieces)), stops))
    }

    fn reading(&self) -> MutexGuard<'_, Reading> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl reader::Reader for Reader {
    async fn read(&self, _: pb::ReadRequest, cx: Cx) -> anyhow::Result<Bytes> {
        let reading = std::mem::replace(&mut *self.reading(), Reading::Broken);
        let mut pieces = match reading {
            Reading::Whole(piece) => {
                let piece = self.1.told(piece, &cx)?;
                *self.reading() = Reading::Ended;
                return Ok(piece);
            }
            Reading::Goes(pieces) => pieces,
            Reading::Ended => {
                *self.reading() = Reading::Ended;
                return Ok(Bytes::default());
            }
            Reading::Broken => {
                anyhow::bail!("the reading has failed, or its next bytes are asked for already")
            }
        };
        let piece = pieces.recv().await;
        let piece = piece.context("the reading stopped before the end")?;
        let piece = self.1.told(piece, &cx)?;
        *self.reading() = match piece.is_empty() {
            true => Reading::Ended,
            false => Reading::Goes(pieces),
        };
        Ok(piece)
    }
}

/// An archive that is no longer than one piece, if heph's cache has it without a wait. A plugin reads
/// thousands of these in one build, the results of small targets. A thread for each would cost more than
/// all the rest of such a call.
///
/// This runs on the plugin's thread, inside its call, so it must not wait. The plugin has only a few
/// threads, and what a read waits for may need them.
fn read_now(content: &dyn Content) -> Option<Piece> {
    let size = usize::try_from(content.byte_size()?).ok()?;
    if size > PIECE || !is_archive(content) {
        return None;
    }
    let from = content.ready_reader()?;
    let mut whole = Vec::with_capacity(size);
    let read = copy_archive(content, from, &mut whole);
    Some(read.map(|()| whole.into()))
}

/// Copies `from`, which reads the archive `content`. An archive of another size than heph's cache says is
/// an error. One that stops between two entries looks like a whole one with fewer entries, and one that
/// does not stop could fill all memory.
fn copy_archive(
    content: &dyn Content,
    from: Box<dyn Read>,
    to: &mut impl Write,
) -> anyhow::Result<()> {
    let size = content.byte_size();
    let most = size.map_or(u64::MAX, |size| size.saturating_add(1));
    let read = io::copy(&mut from.take(most), to).context("reading an artifact")?;
    if let Some(size) = size.filter(|size| *size != read) {
        let more = if read > size { " or more" } else { "" };
        anyhow::bail!(
            "reading an artifact: {read}{more} bytes, and heph's cache says that it has {size}"
        );
    }
    Ok(())
}

fn read(content: &dyn Content, mut to: Pieces<'_>) -> anyhow::Result<()> {
    if is_archive(content) {
        let from = content.reader().context("opening an artifact")?;
        copy_archive(content, from, &mut to)?;
    } else {
        let entries = content.walk().context("opening an artifact")?;
        to = pack_entries(entries, to).context("packing an artifact")?;
    }
    to.flush().context("reading an artifact")
}

/// `why`, with a cancel or a cycle that an `io::Error` hides turned into a separate error, under the
/// same texts. A search of the chain by type never sees the error inside an `io::Error`, because
/// `source()` of an `io::Error` gives the error below that one.
fn shown(why: anyhow::Error) -> anyhow::Error {
    let mut above = Vec::new();
    for link in why.chain() {
        if let Some(hidden) = link.downcast_ref().and_then(hidden) {
            let above = above.into_iter().rev();
            return above.fold(hidden, |why, text: String| why.context(text));
        }
        above.push(link.to_string());
    }
    why
}

fn hidden(error: &io::Error) -> Option<anyhow::Error> {
    let made_of = error.get_ref()?;
    if let Some(error) = made_of.downcast_ref() {
        return hidden(error);
    }
    if made_of.is::<CancelledError>() {
        return Some(CancelledError.into());
    }
    let cycle: &CycleError = made_of.downcast_ref()?;
    Some(cycle.clone().into())
}

/// Sends what is written, piece by piece.
struct Pieces<'a> {
    to: &'a mpsc::Sender<Piece>,
    piece: Vec<u8>,
}

impl<'a> Pieces<'a> {
    fn new(to: &'a mpsc::Sender<Piece>) -> Self {
        let piece = Vec::with_capacity(PIECE);
        Self { to, piece }
    }
}

impl Write for Pieces<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = PIECE - self.piece.len();
        let taken = bytes.get(..room).unwrap_or(bytes);
        self.piece.extend_from_slice(taken);
        if self.piece.len() == PIECE {
            self.flush()?;
            self.piece.reserve_exact(PIECE);
        }
        Ok(taken.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.piece.is_empty() {
            return Ok(());
        }
        let piece = std::mem::take(&mut self.piece);
        let sent = self.to.blocking_send(Ok(piece.into())).ok();
        sent.ok_or_else(|| io::Error::other("nobody reads it any more"))
    }
}
