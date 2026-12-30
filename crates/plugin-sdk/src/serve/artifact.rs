//! What a target produced, as heph hands it out: an archive that heph keeps until this lets go of it.

use crate::callback_error::callback_error;
use anyhow::Context as _;
use hcore::hartifactcontent::tar::TarWalker;
use hcore::hartifactcontent::{Content, ReadSeek, WalkEntry};
use hplugin::eresult::{ArtifactMeta, EResult};
use plugin_abi::protocol::ops::{artifact, reader};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Bytes, Refs};
use std::fs::File;
use std::future::Future;
use std::io::{self, Cursor, Read};
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use tokio::runtime::{Handle, RuntimeFlavor};

/// heph's answer to `executor.result`, for the plugin of that name.
pub(super) fn result(
    reply: &pb::ResultReplyView<'_>,
    mut refs: Refs,
    plugin: &Arc<str>,
) -> anyhow::Result<EResult> {
    let mut metas = Vec::with_capacity(reply.artifacts.len() + reply.support_artifacts.len());
    let mut take = |info: &pb::ArtifactInfoView<'_>, meta: fn(String, String) -> ArtifactMeta| {
        // Without one, nothing can be keyed on it.
        let hashout = info.hashout.unwrap_or_default().to_owned();
        let group = info.group.unwrap_or_default().to_owned();
        metas.push(meta(hashout.clone(), group));
        anyhow::Ok(Arc::new(Artifact {
            handle: artifact::Handle::new(refs.take(info.artifact)?),
            plugin: plugin.clone(),
            hashout,
            byte_size: info.byte_size,
            path: info.path.map(str::to_owned),
        }) as Arc<dyn Content>)
    };
    let artifacts = reply.artifacts.iter();
    let artifacts = artifacts.map(|info| take(info, ArtifactMeta::output));
    let artifacts = artifacts.collect::<anyhow::Result<_>>();
    let support = reply.support_artifacts.iter();
    let support = support.map(|info| take(info, ArtifactMeta::support));
    let support = support.collect::<anyhow::Result<_>>();
    Ok(EResult::new(
        artifacts.context("ResultReply.artifacts")?,
        support.context("ResultReply.support_artifacts")?,
        metas,
    ))
}

/// One artifact. heph's bytes stay where they are for as long as this lives.
struct Artifact {
    handle: artifact::Handle,
    plugin: Arc<str>,
    hashout: String,
    byte_size: Option<u64>,
    /// The same bytes in a file, to be opened while this lives.
    path: Option<String>,
}

impl Artifact {
    fn file(&self) -> anyhow::Result<Option<File>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let file = File::open(path);
        file.with_context(|| format!("opening the artifact {path}"))
            .map(Some)
    }
}

impl Content for Artifact {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        if let Some(file) = self.file()? {
            return Ok(Box::new(file));
        }
        let opened = wait(self.handle.open(Default::default()));
        let opened = opened.map_err(|why| callback_error("open", Some(&self.plugin), why));
        let (reply, mut refs) = opened?;
        Ok(Box::new(Reader {
            handle: Some(reader::Handle::new(refs.take(reply.reader)?)),
            plugin: self.plugin.clone(),
            piece: Cursor::default(),
        }))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(TarWalker::new(self.reader()?)?))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.hashout.clone())
    }

    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(self.file()?.map(|file| Box::new(file) as _))
    }

    fn byte_size(&self) -> Option<u64> {
        self.byte_size
    }
}

/// One reading, piece by piece.
struct Reader {
    /// `None` once it has come to the end.
    handle: Option<reader::Handle>,
    plugin: Arc<str>,
    piece: Cursor<Bytes>,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.piece.read(out)?;
            if read > 0 || out.is_empty() {
                return Ok(read);
            }
            let Some(handle) = &self.handle else {
                return Ok(0);
            };
            let piece = wait(handle.read(Default::default())).map_err(|why| {
                let why = callback_error("read", Some(&self.plugin), why);
                // An `io::Error` does not show its own error's type, but those below it.
                io::Error::other(why.context("reading an artifact"))
            })?;
            if piece.is_empty() {
                self.handle = None;
            }
            self.piece = Cursor::new(piece);
        }
    }
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Waits for heph on this thread: a [`Read`] can do nothing else. Not `futures`' `block_on`, which
/// panics if the author's code is inside of another.
fn wait<F: Future>(answer: F) -> F::Output {
    let mut answer = pin!(answer);
    // heph mostly has it by now, and then no thread has to take over the runtime's other work.
    let first = answer
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    if let Poll::Ready(answered) = first {
        return answered;
    }
    let mut parked = || {
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match answer.as_mut().poll(&mut cx) {
                Poll::Ready(answered) => return answered,
                Poll::Pending => std::thread::park(),
            }
        }
    };
    // The runtime's other work goes to another thread.
    match Handle::try_current().map(|on| on.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(parked),
        _ => parked(),
    }
}
