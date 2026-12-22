//! Guest adapter: wrap a host [`DynExecutor`] back into an [`hplugin::provider::
//! ProviderExecutor`] so plugin code calls back exactly as in-process — the calls
//! are direct stabby vtable dispatch into the host, no serialization.

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use hcore::hartifactcontent::{Content, WalkEntry};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::eresult::{ArtifactMeta, EResult};
use hplugin::provider::{ProviderExecutor, State, states_declared_at};
use hplugin_stabby::abi::{
    DynArtifact, DynExecutor, DynRead, NoteDepOutcome, QueryOutcome, ResultOutcome, StableAddr,
    StableArtifactContentDyn, StableExecutorDyn, StableReadDyn, StatesOutcome,
};
use hplugin_stabby::seam::encode_svec;
use plugin_abi::states_prefix;
use std::io::Read;
use std::sync::Arc;

/// Forwards `ProviderExecutor` calls to the host over the stable ABI.
pub struct GuestExecutor {
    exec: DynExecutor,
    /// The plugin whose call this executor serves, named in a callback's
    /// error. `None` for a component wrapped without a plugin name.
    plugin: Option<Arc<str>>,
}

impl GuestExecutor {
    pub fn new(exec: DynExecutor) -> Self {
        Self::of_plugin(exec, None)
    }

    /// [`new`](Self::new) for a call of `plugin`'s component.
    pub fn of_plugin(exec: DynExecutor, plugin: Option<Arc<str>>) -> Self {
        Self { exec, plugin }
    }

    /// The error of `callback`'s failed outcome, `error` (an encoded wire
    /// `Error`), the callback having asked about `through`
    /// ([`callback_failed`]).
    fn failed(&self, callback: &str, through: Option<&Addr>, error: &[u8]) -> anyhow::Error {
        callback_failed(callback, self.plugin.as_deref(), through, error)
    }

    /// The host's answer to `prefix` through the `states_under` slot, which
    /// `callback` names: a package path, or a request [`states_prefix`]
    /// encoded.
    async fn states(&self, callback: &str, prefix: &str) -> Result<Vec<State>> {
        let StatesOutcome { ok, error, states } = self.exec.states_under(prefix.into()).await;
        if !ok {
            return Err(self.failed(callback, None, &error));
        }
        let mut out = Vec::with_capacity(states.len());
        for b in states.iter() {
            let pb = plugin_abi::decode::<plugin_abi::pb::State>(&b[..])
                .with_context(|| format!("decoding pb::State from host {callback} callback"))?;
            out.push(
                plugin_abi::convert::state_from_pb(pb).with_context(|| {
                    format!("decoding a state from the host {callback} callback")
                })?,
            );
        }
        Ok(out)
    }
}

#[cfg(test)]
mod callback_errors;
#[cfg(test)]
mod states_at;

/// What a host callback's error hint says, so a plugin's error that is really
/// the host's reads as one.
pub(crate) const CALLBACK_HINT: &str =
    "the failure is in heph, not in the plugin: fix the cause named above";

/// The error a host callback named `callback` returns to plugin code, for the
/// host's error `host`, `plugin` being the plugin whose call made it.
///
/// A cancel or a cycle stays typed, so the plugin's reply carries it as
/// itself. Anything else becomes a [`Diagnostic`] that names only the plugin
/// and the callback (`plugin `go`: host callback `note_dep` failed`), with a
/// hint that the failure is heph's, over the host's chain: the host's frames
/// stay frames below it, so the plugin's reply sends them as the
/// diagnostic's causes and the failure box shows them under it. A
/// diagnostic the host sent (a host function's, through `call_registered`)
/// becomes the guest's, its location, snippet and hints kept, and only its
/// message stays among the causes, where it was on the chain. The host caps
/// and escapes it all on decode, like any plugin diagnostic.
///
/// [`Diagnostic`]: hplugin::diagnostic::Diagnostic
pub(crate) fn callback_error(
    callback: &str,
    plugin: Option<&str>,
    host: anyhow::Error,
) -> anyhow::Error {
    use hplugin::diagnostic::{Diagnostic, Hint, HintKind, Stage, find_diagnostic};
    if plugin_abi::convert::is_cycle(&host) || hplugin::error::is_cancelled(&host) {
        return host;
    }
    let message = match plugin {
        Some(p) => format!("plugin `{p}`: host callback `{callback}` failed"),
        None => format!("host callback `{callback}` failed"),
    };
    let hint = Hint::new(HintKind::Other, CALLBACK_HINT);
    let Some(sent) = find_diagnostic(&host) else {
        // The stage is the host's to give on decode; `Spec` is what a
        // callback during `get` / `list` mostly is.
        let d = Diagnostic::new(Stage::Spec, message).with_hint(hint);
        return host.context(d);
    };
    // The host's diagnostic becomes the guest's, its location, snippet and
    // hints kept, so its place in the causes is its message alone: they
    // are the frames above it, its message, then the frames below it.
    use plugin_abi::convert::{
        ChainFrames, Rebuild, Typed, TypedError, chain_frames, rebuild_chain,
    };
    let mut d = sent.clone();
    let ChainFrames { frames, causes } = chain_frames(&host, Some(Typed::Diagnostic));
    // The guest's message restates nothing: the host's is now a cause. A
    // host diagnostic that restated its source says the frames under it
    // already, so they are not causes of their own.
    let below = if sent.restates_source {
        Vec::new()
    } else {
        causes
    };
    d.restates_source = false;
    let causes = frames
        .into_iter()
        .chain(std::iter::once(std::mem::replace(&mut d.message, message)))
        .chain(below)
        .collect();
    d.hints.push(hint);
    let chain = ChainFrames {
        frames: Vec::new(),
        causes,
    };
    rebuild_chain(Some(TypedError::Diagnostic(d)), chain, Rebuild::default())
}

/// [`callback_error`] for a callback whose outcome failed with `error`, the
/// host's error as it crossed: an encoded wire `Error`, decoded as any wire
/// error is ([`error_from_bytes`](plugin_abi::convert::error_from_bytes)):
/// its typed error as itself, its chain rebuilt frame for frame around it,
/// under the same caps. A cycle is the host's path, under the same bounds
/// as a wire path; when that path is empty or not kept it is one through
/// `through`, the address the callback asked about (`note_dep` and `result`
/// ask about one), else naming none. Nothing is read out of a frame's text.
fn callback_failed(
    callback: &str,
    plugin: Option<&str>,
    through: Option<&Addr>,
    error: &[u8],
) -> anyhow::Error {
    let host = plugin_abi::convert::error_from_bytes(
        error,
        hplugin::diagnostic::Stage::Spec,
        None,
        through,
    );
    callback_error(callback, plugin, host)
}

impl ProviderExecutor for GuestExecutor {
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, Result<()>> {
        // Synchronous stable call — no boxed future across the seam.
        let NoteDepOutcome { ok, error } = self.exec.note_dep(StableAddr::from(addr));
        Box::pin(async move {
            if ok {
                Ok(())
            } else {
                Err(self.failed("note_dep", Some(addr), &error))
            }
        })
    }

    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
        Box::pin(async move {
            let ResultOutcome {
                ok,
                error,
                artifacts: sent,
            } = self.exec.result(StableAddr::from(addr)).await;
            if !ok {
                return Err(self.failed("result", Some(addr), &error));
            }
            let mut artifacts: Vec<Arc<dyn Content>> = Vec::with_capacity(sent.len());
            let mut meta = Vec::with_capacity(sent.len());
            for a in sent {
                let hashout = a.hashout().to_string();
                artifacts.push(Arc::new(StableContent { handle: a }) as Arc<dyn Content>);
                // The seam carries hashouts only: no group, no type.
                meta.push(ArtifactMeta::opaque(hashout));
            }
            Ok(Arc::new(EResult {
                artifacts,
                support_artifacts: vec![],
                artifacts_meta: meta.into(),
            }))
        })
    }

    fn query<'a>(
        &'a self,
        m: &'a Matcher,
        extra_skip: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Addr>>> {
        Box::pin(async move {
            let matcher_pb = encode_svec(&plugin_abi::convert::matcher_to_pb(m));
            let skip: stabby::vec::Vec<stabby::string::String> =
                extra_skip.iter().map(|s| s.clone().into()).collect();
            let QueryOutcome { ok, error, addrs } = self.exec.query(matcher_pb, skip).await;
            if !ok {
                return Err(self.failed("query", None, &error));
            }
            let mut out = Vec::with_capacity(addrs.len());
            for a in addrs.iter() {
                let a = a.as_str();
                out.push(hmodel::htaddr::parse_addr(a).with_context(|| {
                    format!("parsing the address {a:?} the host's query callback returned")
                })?);
            }
            Ok(out)
        })
    }

    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
        Box::pin(async move {
            // `prefix` can be a user's text (an address argument), which must
            // not get to pick another kind of request. No package is under it.
            if states_prefix::is_reserved(prefix.as_str()) {
                return Ok(Vec::new());
            }
            self.states("states_under", prefix.as_str()).await
        })
    }

    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, Result<Vec<State>>> {
        Box::pin(async move {
            if crate::capabilities::host_capabilities().states_at {
                return match states_prefix::encode_states_at(pkg.as_str()) {
                    Some(request) => self.states("states_at", &request).await,
                    None => Ok(Vec::new()),
                };
            }
            // No package has a NUL in its path, so there is nothing to ask.
            if pkg.as_str().contains('\0') {
                return Ok(Vec::new());
            }
            // The trait's default: a host that did not announce `states_at`
            // would read the request as a package path nothing is under.
            Ok(states_declared_at(self.states_under(pkg).await?, pkg))
        })
    }
}

/// A host artifact, streamed guest-side over the stable ABI: `reader()` opens a
/// fresh streaming reader on the host handle (no buffering); `walk()` runs the tar
/// walker over that stream (artifacts are tar — the only content the cache
/// produces today). The handle owns the host `Content` for its lifetime.
struct StableContent {
    handle: DynArtifact,
}

impl Content for StableContent {
    fn reader(&self) -> Result<Box<dyn Read>> {
        // In-process: if the host artifact is a real on-disk file, open it
        // directly — no per-chunk hop across the seam. Empty path => stream over
        // the handle (synthetic / non-file content).
        let p = self.handle.path();
        if !p.is_empty() {
            return Ok(Box::new(
                std::fs::File::open(&*p).with_context(|| format!("open artifact file {p}"))?,
            ));
        }
        Ok(Box::new(GuestRead::new(self.handle.open())))
    }
    fn walk(&self) -> Result<Box<dyn Iterator<Item = Result<WalkEntry>> + '_>> {
        Ok(Box::new(hcore::hartifactcontent::tar::TarWalker::new(
            self.reader()?,
        )?))
    }
    fn seekable_reader(&self) -> Result<Option<Box<dyn hcore::hartifactcontent::ReadSeek + Send>>> {
        // A file-backed artifact is seekable directly; the stream handle is not.
        let p = self.handle.path();
        if p.is_empty() {
            return Ok(None);
        }
        Ok(Some(Box::new(
            std::fs::File::open(&*p).with_context(|| format!("open artifact file {p}"))?,
        )))
    }
    fn hashout(&self) -> Result<String> {
        Ok(self.handle.hashout().to_string())
    }
    fn byte_size(&self) -> Option<u64> {
        match self.handle.byte_size() {
            u64::MAX => None,
            n => Some(n),
        }
    }
}

/// Adapts a stable [`DynRead`] (chunk-pull) to `std::io::Read`: serves the current
/// chunk via a `Cursor`, pulling the next chunk when it drains; an empty chunk is EOF.
/// The cursor reads the chunk the host handed over in place, never a copy of it.
struct GuestRead {
    inner: DynRead,
    cur: std::io::Cursor<stabby::vec::Vec<u8>>,
}

impl GuestRead {
    fn new(inner: DynRead) -> Self {
        Self {
            inner,
            cur: std::io::Cursor::new(stabby::vec::Vec::new()),
        }
    }
}

impl Read for GuestRead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.cur.read(out)?;
            if n > 0 {
                return Ok(n);
            }
            // Current chunk drained — pull the next; empty = EOF.
            let chunk = self.inner.read_chunk();
            if chunk.is_empty() {
                return Ok(0);
            }
            self.cur = std::io::Cursor::new(chunk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::WalkEntry;
    use hmodel::htaddr::parse_addr;
    use hplugin_stabby::host::HostExecutor;
    use std::io::Read;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct MockExec {
        note_deps: AtomicU32,
    }
    impl ProviderExecutor for MockExec {
        fn note_dep<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<()>> {
            self.note_deps.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(()) })
        }
        fn result<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
            Box::pin(async {
                Ok(Arc::new(EResult {
                    artifacts: vec![Arc::new(Bytes(big_payload())) as Arc<dyn Content>],
                    support_artifacts: vec![],
                    artifacts_meta: [ArtifactMeta::opaque("h1")].into(),
                }))
            })
        }
        fn query<'a>(
            &'a self,
            _m: &'a Matcher,
            _s: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Addr>>> {
            Box::pin(async { Ok(vec![]) })
        }
    }

    struct Bytes(Vec<u8>);
    impl Content for Bytes {
        fn reader(&self) -> Result<Box<dyn Read>> {
            Ok(Box::new(std::io::Cursor::new(self.0.clone())))
        }
        fn walk(&self) -> Result<Box<dyn Iterator<Item = Result<WalkEntry>> + '_>> {
            anyhow::bail!("no walk in test")
        }
        fn hashout(&self) -> Result<String> {
            Ok("h1".into())
        }
    }

    /// A payload spanning several 64 KiB stream chunks, to prove the streaming
    /// reader reassembles across chunk boundaries (not whole-buffered, not truncated).
    fn big_payload() -> Vec<u8> {
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    // The hot path crosses the stable ABI (host adapter -> stabby dyn -> guest
    // adapter) and back, same process — proving the conversions before the cdylib.
    #[test]
    fn hot_path_roundtrip() {
        let mock = Arc::new(MockExec {
            note_deps: AtomicU32::new(0),
        });
        let dynexec = HostExecutor::wrap_inline(mock.clone() as Arc<dyn ProviderExecutor>);
        let guest = GuestExecutor::new(dynexec);
        let addr = parse_addr("//pkg/a:b").expect("parse addr");

        futures::executor::block_on(guest.note_dep(&addr)).expect("note_dep");
        assert_eq!(mock.note_deps.load(Ordering::Relaxed), 1);

        let eres = futures::executor::block_on(guest.result(&addr)).expect("result");
        assert_eq!(eres.artifacts.len(), 1);
        assert_eq!(eres.artifacts_meta[0].hashout, "h1");
        // The artifact streams across the seam in chunks; the guest reader must
        // reproduce the full payload exactly.
        let mut buf = Vec::new();
        eres.artifacts[0]
            .reader()
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        assert_eq!(buf, big_payload());
        // A second reader() opens a fresh stream (reader is re-openable).
        let mut buf2 = Vec::new();
        eres.artifacts[0]
            .reader()
            .unwrap()
            .read_to_end(&mut buf2)
            .unwrap();
        assert_eq!(buf2, big_payload());
    }

    struct MockExecFile {
        path: std::path::PathBuf,
    }
    impl ProviderExecutor for MockExecFile {
        fn note_dep<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn result<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
            let path = self.path.clone();
            Box::pin(async move {
                Ok(Arc::new(EResult {
                    artifacts: vec![Arc::new(FileBacked { path }) as Arc<dyn Content>],
                    support_artifacts: vec![],
                    artifacts_meta: [ArtifactMeta::opaque("h2")].into(),
                }))
            })
        }
        fn query<'a>(
            &'a self,
            _m: &'a Matcher,
            _s: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Addr>>> {
            Box::pin(async { Ok(vec![]) })
        }
    }

    /// A file-backed artifact: its byte stream deliberately errors, so reading it
    /// at all proves the consumer went through `file_path`, not `reader()`/`open()`.
    struct FileBacked {
        path: std::path::PathBuf,
    }
    impl Content for FileBacked {
        fn reader(&self) -> Result<Box<dyn Read>> {
            anyhow::bail!("file-backed artifact must be read via file_path, not the stream")
        }
        fn walk(&self) -> Result<Box<dyn Iterator<Item = Result<WalkEntry>> + '_>> {
            anyhow::bail!("no walk in test")
        }
        fn hashout(&self) -> Result<String> {
            Ok("h2".into())
        }
        fn file_path(&self) -> Option<std::path::PathBuf> {
            Some(self.path.clone())
        }
    }

    // A file-backed result artifact crosses the seam as a PATH: the guest opens the
    // real file directly rather than streaming chunks over the vtable. (The host
    // Content's stream bails, so any successful read proves the path was used.)
    #[test]
    fn file_backed_artifact_reads_from_disk_not_stream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("art.bin");
        std::fs::write(&path, big_payload()).expect("write artifact");

        let mock = Arc::new(MockExecFile { path });
        let dynexec = HostExecutor::wrap_inline(mock as Arc<dyn ProviderExecutor>);
        let guest = GuestExecutor::new(dynexec);
        let addr = parse_addr("//pkg/a:b").expect("parse addr");

        let eres = futures::executor::block_on(guest.result(&addr)).expect("result");
        assert_eq!(eres.artifacts.len(), 1);

        let mut buf = Vec::new();
        eres.artifacts[0]
            .reader()
            .expect("reader opens the file directly")
            .read_to_end(&mut buf)
            .expect("read");
        assert_eq!(buf, big_payload(), "bytes must match the on-disk file");

        // seekable_reader() also serves the real file (enables tar-index/FUSE paths).
        let mut seek = eres.artifacts[0]
            .seekable_reader()
            .expect("seekable_reader")
            .expect("Some for file-backed");
        let mut buf2 = Vec::new();
        seek.read_to_end(&mut buf2).expect("read seekable");
        assert_eq!(buf2, big_payload());
    }

    // The host-side mirror of the guest's panic containment: a panicking
    // executor callback body (an engine bug) is spawned on the host runtime,
    // caught by tokio's task harness, and surfaces to the plugin as an error —
    // never an unwind through the extern shim (which would abort).
    #[test]
    fn host_callback_panic_surfaces_as_error_not_abort() {
        struct PanicExec;
        impl ProviderExecutor for PanicExec {
            fn result<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, Result<Arc<EResult>>> {
                Box::pin(async { panic!("engine exploded") })
            }
            fn query<'a>(
                &'a self,
                _m: &'a Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, Result<Vec<Addr>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
        }

        // A real runtime so wrap() captures a handle and takes the spawn path.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let dynexec = HostExecutor::wrap(
                Arc::new(PanicExec) as Arc<dyn ProviderExecutor>,
                tokio::runtime::Handle::current(),
            );
            let guest = GuestExecutor::new(dynexec);
            let addr = parse_addr("//pkg/a:b").expect("parse addr");
            let msg = match guest.result(&addr).await {
                Ok(_) => panic!("panic must surface as an error"),
                Err(e) => format!("{e:#}"),
            };
            assert!(msg.contains("result"), "names the callback: {msg}");
            assert!(msg.contains("panicked"), "states it panicked: {msg}");
            assert!(
                msg.contains("engine exploded"),
                "carries the payload: {msg}"
            );
        });
    }
}
