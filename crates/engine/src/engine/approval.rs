//! Approval gate: a target may declare `approval = True` / `approval = {required,
//! notice}` (see [`hplugin::provider::Approval`]). When `required`, the engine
//! pauses the target's execution and asks a host-supplied [`ApprovalHandler`] for
//! an explicit decision before running the driver. The handler is the seam
//! between the engine and the front-end (the interactive TUI, a stdin prompt, or
//! `--auto-approve`); the engine itself stays UI-agnostic.
//!
//! The notice — the contents of the input groups named in `approval.notice` —
//! is never rendered here, written anywhere, or held in memory. At gate time
//! the engine resolves those inputs (it is the only place that can) and hands
//! the handler where each artifact's bytes are kept: a [`NoticeSource`] per
//! artifact. An artifact that lived only in this process's memory — the tmp
//! tier's copy of a `cache = False` input — is first spilled into the durable
//! local cache under its own `{hashin}_{nanos}` key. Every reader, the live
//! view and another process alike, then renders the text from the store with
//! [`read_notice_from_store`], capped (see [`hcore::approval_notice`]).
//! Diagnostics only: none of it reaches a hash, a sandbox, an env or an argv.

use crate::engine::Engine;
use crate::engine::driver::targetdef::InputOrigin;
use crate::engine::link::LinkedTargetDef;
use crate::engine::local_cache::{
    CacheArtifact, LocalCache, MANIFEST_CURRENT, ManifestArtifactType,
};
use crate::engine::provider::TargetSpec;
use crate::engine::request_state::RequestState;
use crate::engine::result::{PassthroughContent, ResultOptions};
use anyhow::Context;
use async_trait::async_trait;
use hcore::approval_notice::{NOTICE_READ_CAP, NoticeOrigin, NoticeRoots, NoticeSource};
use hcore::hartifactcontent::{Content, Origin, WalkEntryKind};
use hcore::hasync::StdCancellationToken;
use hmodel::htaddr::{Addr, parse_addr};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

/// One notice shown to the user before they approve/reject: the input group
/// name and where its text is kept, artifact by artifact, in order. Never the
/// text: a reader renders it with [`read_notice_from_store`].
#[derive(Debug, Clone)]
pub struct ApprovalNotice {
    pub name: String,
    pub sources: Vec<NoticeSource>,
}

/// A pending approval handed to the [`ApprovalHandler`]: the target being gated,
/// its (possibly empty) notices, and where their sources are read from.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub addr: String,
    pub notices: Vec<ApprovalNotice>,
    pub roots: NoticeRoots,
}

/// Host-side decision maker for approval-gated targets. Implemented by the CLI
/// front-end (interactive TUI, stdin prompt, or auto-approve). Returning `false`
/// fails the target with [`crate::engine::error::ApprovalDeniedError`].
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    /// Resolve a single approval request. `ctoken` fires if the run is
    /// cancelled; the handler should stop waiting and return (typically `false`).
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool>;
}

/// What an approval notice calls an input: the name the target gave it, or the
/// option it was declared in when it has none. `None` for an input with
/// neither, which no notice shows.
pub(crate) fn notice_name(dep_name: &str, origin: InputOrigin) -> Option<&str> {
    if dep_name.is_empty() {
        origin.label()
    } else {
        Some(dep_name)
    }
}

/// The error on a notice that shows none of the inputs `names` are of (see
/// [`notice_name`]), with the names that would.
fn no_such_notice<'a>(
    name: &str,
    addr: &Addr,
    names: impl Iterator<Item = Option<&'a str>>,
) -> anyhow::Error {
    let mut usable = std::collections::BTreeSet::new();
    let mut nameless = 0_usize;
    for name in names {
        match name {
            Some(name) => {
                usable.insert(name);
            }
            None => nameless += 1,
        }
    }
    let mut msg = format!("approval notice `{name}` names no input of {addr}");
    if !usable.is_empty() {
        let usable: Vec<String> = usable.into_iter().map(|n| format!("`{n}`")).collect();
        msg.push_str(&format!("; it can name {}", usable.join(", ")));
    }
    if nameless > 0 {
        msg.push_str(&format!(
            "; {nameless} of the target's inputs {} no name a notice can use",
            if nameless == 1 { "has" } else { "have" },
        ));
    }
    anyhow::anyhow!(msg)
}

impl Engine {
    /// Validate that the target can be gated at all, and that every
    /// `approval.notice` name shows at least one input of it. Called from
    /// `get_def_inner` once the def's input set is finalized — so a bad
    /// declaration fails at definition time, before any result resolution or
    /// execution, and the error is the same on every path (cache hit or miss).
    /// `names` are the inputs' ([`notice_name`]).
    ///
    /// An `entrypoint` cannot: [`Self::gate_approval`] stands before a build,
    /// and an entrypoint is never built, only invoked (`Engine::invoke`), so
    /// the declaration would be ignored without a word.
    pub(crate) fn validate_approval<'a>(
        spec: &TargetSpec,
        addr: &Addr,
        entrypoint: bool,
        names: impl Iterator<Item = Option<&'a str>> + Clone,
    ) -> anyhow::Result<()> {
        if !spec.approval.required {
            return Ok(());
        }
        if entrypoint {
            anyhow::bail!(
                "`approval` is not accepted on {addr}, an entrypoint (`entrypoint = True`): \
                 running one never asks. Drop `approval`; to be asked before each run, put it on \
                 a build target with `cache = False` and add that target to the entrypoint's `deps`"
            );
        }
        for name in &spec.approval.notice {
            if !names.clone().any(|n| n == Some(name.as_str())) {
                return Err(no_such_notice(name, addr, names));
            }
        }
        Ok(())
    }

    /// Gate a target's execution on user approval. A no-op unless
    /// `spec.approval.required`. Collects the notice inputs' sources, asks the
    /// request's [`ApprovalHandler`], and returns an [`ApprovalDeniedError`] if
    /// the user (or auto-approve policy) says no. Errors if a target requires
    /// approval but no handler is configured for the request — better to fail
    /// loudly than to silently run a gated target.
    ///
    /// [`ApprovalDeniedError`]: crate::engine::error::ApprovalDeniedError
    pub(crate) async fn gate_approval(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        spec: &TargetSpec,
        def: &LinkedTargetDef,
    ) -> anyhow::Result<()> {
        if !spec.approval.required {
            return Ok(());
        }
        let addr = &def.target.addr;
        let handler = rs.data.approval.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "target {} requires approval but no approval handler is configured \
                 (run interactively or pass --auto-approve)",
                addr.format()
            )
        })?;

        let mut notices = Vec::with_capacity(spec.approval.notice.len());
        for name in &spec.approval.notice {
            let sources = self
                .clone()
                .notice_sources(rs, def, name)
                .await
                .with_context(|| {
                    format!("collecting approval notice `{name}` for {}", addr.format())
                })?;
            notices.push(ApprovalNotice {
                name: name.clone(),
                sources,
            });
        }

        let req = ApprovalRequest {
            addr: addr.format(),
            notices,
            roots: NoticeRoots {
                home: self.home.to_path_buf(),
                root: self.root().to_path_buf(),
            },
        };
        // Counted before the prompt so a cancelled/errored gate still registers
        // as requested even when no decision lands.
        htelemetry::telemetry::record_approval_requested();
        let approved = handler
            .request_approval(req, rs.ctoken())
            .await
            .with_context(|| format!("requesting approval for {}", addr.format()))?;
        htelemetry::telemetry::record_approval_decision(approved);
        if !approved {
            return Err(anyhow::Error::new(
                crate::engine::error::ApprovalDeniedError { addr: addr.clone() },
            ));
        }
        Ok(())
    }

    /// Resolve every input the notice `name` shows ([`notice_name`]) and return
    /// where each of their artifacts is kept, in order. The notice name is
    /// validated up front by [`Self::validate_approval`]; an empty match here
    /// means the group it names expands to no member, which is still surfaced
    /// as an error.
    ///
    /// Every source is readable from the store once this returns: a revision
    /// the tmp tier held in memory is spilled into the durable cache, and the
    /// manifest of every cache revision named is waited out of the write
    /// queue and checked present; a source file is checked present in the
    /// workspace. An artifact with no nameable origin is an error, not a
    /// silently unreadable notice.
    async fn notice_sources(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        name: &str,
    ) -> anyhow::Result<Vec<NoticeSource>> {
        let inputs: Vec<_> = def
            .inputs
            .iter()
            .filter(|i| notice_name(&i.dep_name, i.origin) == Some(name))
            .collect();
        if inputs.is_empty() {
            let names = def
                .inputs
                .iter()
                .map(|i| notice_name(&i.dep_name, i.origin));
            return Err(no_such_notice(name, &def.target.addr, names));
        }

        let mut sources = Vec::new();
        for input in inputs {
            let addr = &input.target.addr;
            let res = self
                .clone()
                .result_for(rs.clone(), &input.r#ref, &ResultOptions::default())
                .await
                .with_context(|| format!("resolving notice input {}", addr.format()))?;
            for artifact in &res.artifacts {
                let origin = artifact.origin().with_context(|| {
                    format!(
                        "notice input {} has an artifact no reader can find again",
                        addr.format()
                    )
                })?;
                self.persist_origin(&origin, rs.ctoken())
                    .await
                    .with_context(|| format!("storing notice input {}", addr.format()))?;
                sources.push(NoticeSource {
                    addr: addr.format(),
                    origin: self.notice_origin(origin)?,
                });
            }
        }
        Ok(sources)
    }

    /// Make `origin` readable by another process: spill a tmp revision it
    /// names into the durable cache, then wait its manifest out of the write
    /// queue. A source file is the workspace's own and is only checked
    /// present.
    pub(super) async fn persist_origin(
        &self,
        origin: &Origin,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<()> {
        match origin {
            Origin::Cache { addr, revision, .. } => {
                let addr = parse_addr(addr).with_context(|| format!("parsing {addr}"))?;
                let tmp = Arc::clone(&self.local_cache_tmp);
                if tmp.is_resident(&addr, revision) {
                    // Its durable write goes under the target's gateway like
                    // any other. Waiting for it cannot deadlock: the input is
                    // resolved, so what holds it is a build of a dep of the
                    // target asking, as when that dep was resolved.
                    let gateway = self
                        .result_lock()
                        .lock_target(&addr, ctoken)
                        .await
                        .with_context(|| format!("locking {addr}"))?;
                    let (a, r) = (addr.clone(), revision.clone());
                    // Off the workers: it moves bytes into the durable cache.
                    // The gateway goes with it, so it covers the write even
                    // when this future is dropped.
                    hcore::blocking::run(move || {
                        let _gateway = gateway;
                        tmp.persist_revision(&a, &r)
                    })
                    .await?;
                }
                // The manifest is a revision's last write, so once it is
                // committed so are its blobs.
                if !self.exists_local(&addr, revision, MANIFEST_CURRENT).await? {
                    anyhow::bail!("revision {revision} of {addr} is not in the local cache");
                }
                Ok(())
            }
            Origin::File { path, .. } => {
                if !path.is_file() {
                    anyhow::bail!("source file {} is gone", path.display());
                }
                Ok(())
            }
            Origin::View { source, .. } => Box::pin(self.persist_origin(source, ctoken)).await,
        }
    }

    /// `origin` as a session records it: a source file relative to the
    /// workspace root, the rest as they are.
    fn notice_origin(&self, origin: Origin) -> anyhow::Result<NoticeOrigin> {
        Ok(match origin {
            Origin::Cache {
                addr,
                revision,
                hashout,
            } => NoticeOrigin::Cache {
                addr,
                revision,
                hashout,
            },
            Origin::File {
                path,
                out_path,
                x,
                hashout,
            } => {
                let rel = path.strip_prefix(self.root()).with_context(|| {
                    format!("source file {} is outside the workspace", path.display())
                })?;
                NoticeOrigin::File {
                    path: rel.to_string_lossy().into_owned(),
                    out_path,
                    x,
                    hashout,
                }
            }
            Origin::View { source, paths } => NoticeOrigin::View {
                source: Box::new(self.notice_origin(*source)?),
                paths: paths
                    .into_iter()
                    .map(|(s, d)| {
                        (
                            s.to_string_lossy().into_owned(),
                            d.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            },
        })
    }
}

/// Render a notice from its [`NoticeSource`]s, read-only: no engine, no
/// build, no fetch, no write — what every reader does, the live view and an
/// attached viewer in another process alike. Capped at [`NOTICE_READ_CAP`]
/// bytes (see [`read_notice_capped`]). Matches
/// [`hcore::approval_notice::ReadNotice`].
pub fn read_notice_from_store(roots: &NoticeRoots, sources: &[NoticeSource]) -> Option<String> {
    read_notice_capped(roots, sources, NOTICE_READ_CAP)
}

/// [`read_notice_from_store`] with a cap of `cap` bytes. The files of the
/// sources are concatenated in order, rendered lossily (a notice is shown to a
/// human, not parsed); past `cap` bytes no file is read further, and the text
/// ends with a line naming the total size and the input to
/// `heph inspect outputs` for the rest.
///
/// `None` — show [`hcore::approval_notice::NOTICE_UNAVAILABLE`] — when there
/// are no sources, or any of them is not where it was recorded: a revision
/// gc'd since, a hashout the revision no longer holds, a source file that is
/// gone or (read through to its end) no longer hashes to what was recorded.
/// Blocking: call it off the render task.
pub fn read_notice_capped(
    roots: &NoticeRoots,
    sources: &[NoticeSource],
    cap: usize,
) -> Option<String> {
    if sources.is_empty() {
        return None;
    }
    let mut store = Store { roots, cache: None };
    let mut text = CappedText::new(cap);
    let mut read = || -> anyhow::Result<bool> {
        for source in sources {
            let found = store.each_file(&source.origin, &mut |_, data, size| {
                text.file(data, size, &source.addr)
            })?;
            if !found {
                return Ok(false);
            }
        }
        Ok(true)
    };
    match read() {
        Ok(true) => Some(text.finish()),
        Ok(false) => None,
        Err(e) => {
            tracing::debug!(error = %format!("{e:#}"), "approval notice unavailable");
            None
        }
    }
}

/// Where one read of a notice finds its sources: the roots, and the local
/// cache, opened on first use.
struct Store<'a> {
    roots: &'a NoticeRoots,
    cache: Option<Arc<dyn LocalCache>>,
}

/// Called with a file's path, its bytes (unread) and its size.
type EachFile<'f> = dyn FnMut(&Path, Box<dyn Read>, u64) -> anyhow::Result<()> + 'f;

impl Store<'_> {
    /// Call `f` with each file `origin` names, in order: its path (what a
    /// view maps), its bytes (unread) and its size. `Ok(false)` when it is not
    /// where it was recorded.
    fn each_file(&mut self, origin: &NoticeOrigin, f: &mut EachFile<'_>) -> anyhow::Result<bool> {
        if let NoticeOrigin::View { source, paths } = origin {
            let paths: std::collections::HashMap<&Path, &Path> = paths
                .iter()
                .map(|(s, d)| (Path::new(s.as_str()), Path::new(d.as_str())))
                .collect();
            return self.each_file(source, &mut |path, data, size| match paths.get(path) {
                Some(dst) => f(dst, data, size),
                None => Ok(()),
            });
        }
        let Some(content) = self.open(origin)? else {
            return Ok(false);
        };
        for entry in content.walk().context("walk notice artifact")? {
            let entry = entry.context("read notice artifact entry")?;
            if let WalkEntryKind::File { data, size, .. } = entry.kind {
                f(&entry.path, data, size)?;
            }
        }
        Ok(true)
    }

    /// The content a cache entry or a source file names, or `None` when it
    /// is not there.
    fn open(&mut self, origin: &NoticeOrigin) -> anyhow::Result<Option<Arc<dyn Content>>> {
        Ok(match origin {
            NoticeOrigin::Cache {
                addr,
                revision,
                hashout,
            } => {
                let addr = parse_addr(addr).with_context(|| format!("parsing {addr}"))?;
                let Some(cache) = self.cache()? else {
                    return Ok(None);
                };
                let Some(manifest) = Engine::read_manifest_from(&cache, &addr, revision)? else {
                    return Ok(None);
                };
                manifest
                    .artifacts
                    .iter()
                    .find(|a| a.r#type == ManifestArtifactType::Output && &a.hashout == hashout)
                    .map(|a| -> Arc<dyn Content> {
                        Arc::new(CacheArtifact::from_manifest(&addr, revision, a, cache))
                    })
            }
            NoticeOrigin::File {
                path,
                out_path,
                x,
                hashout,
            } => {
                let path = self.roots.root.join(path);
                if !path.is_file() {
                    return Ok(None);
                }
                Some(Arc::new(PassthroughContent::new(
                    path.to_string_lossy().into_owned(),
                    out_path.clone(),
                    *x,
                    hashout.clone(),
                )))
            }
            // Walked through its source by `each_file`.
            NoticeOrigin::View { .. } => None,
        })
    }

    /// The local cache under `home`, read-only, opened once. `None` when the
    /// home has no cache: a read-only handle never creates the database, so
    /// that is checked first and answered at once rather than through the
    /// pool's open retry.
    fn cache(&mut self) -> anyhow::Result<Option<Arc<dyn LocalCache>>> {
        if let Some(cache) = &self.cache {
            return Ok(Some(Arc::clone(cache)));
        }
        let home = &self.roots.home;
        let db = crate::engine::local_cache::cache_db_path(home);
        if !db.exists() {
            return Ok(None);
        }
        let sqlite = Arc::new(
            crate::engine::local_cache_sqlite::LocalCacheSQLite::open_read_only(db)
                .context("opening the local cache read-only")?,
        );
        let blobs = Arc::new(crate::engine::local_cache_fs::LocalCacheFS::new(
            crate::engine::local_cache::cache_blobs_dir(home),
        )?);
        // The threshold only routes writes, and this handle makes none.
        let cache: Arc<dyn LocalCache> = Arc::new(
            crate::engine::local_cache_spill::LocalCacheSpill::new(sqlite, blobs, usize::MAX),
        );
        self.cache = Some(Arc::clone(&cache));
        Ok(Some(cache))
    }
}

/// A notice's text, up to `cap` bytes: each file rendered lossily, and past
/// the cap only counted, never read.
struct CappedText {
    out: String,
    cap: usize,
    /// Bytes read into `out` so far (before lossy rendering).
    read: u64,
    /// Bytes of every file seen, read or not.
    total: u64,
    /// The input whose file the cap fell in.
    truncated_in: Option<String>,
}

impl CappedText {
    fn new(cap: usize) -> Self {
        Self {
            out: String::new(),
            cap,
            read: 0,
            total: 0,
            truncated_in: None,
        }
    }

    fn file(&mut self, data: Box<dyn Read>, size: u64, addr: &str) -> anyhow::Result<()> {
        self.total = self.total.saturating_add(size);
        let room = (self.cap as u64).saturating_sub(self.read);
        if room > 0 {
            let mut bytes = Vec::new();
            data.take(room)
                .read_to_end(&mut bytes)
                .context("reading notice file")?;
            self.read = self.read.saturating_add(bytes.len() as u64);
            self.out.push_str(&String::from_utf8_lossy(&bytes));
        }
        if size > room && self.truncated_in.is_none() {
            self.truncated_in = Some(addr.to_owned());
        }
        Ok(())
    }

    fn finish(mut self) -> String {
        if let Some(addr) = self.truncated_in {
            if !self.out.is_empty() && !self.out.ends_with('\n') {
                self.out.push('\n');
            }
            self.out.push_str(&format!(
                "… notice truncated: {} of {} bytes shown; full text: heph inspect outputs {addr}\n",
                self.read, self.total
            ));
        }
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CappedText, Engine, InputOrigin, TargetSpec, no_such_notice, notice_name, parse_addr,
    };
    use hplugin::provider::Approval;

    fn render(cap: usize, files: &[(&str, &[u8])]) -> String {
        let mut text = CappedText::new(cap);
        for (addr, body) in files {
            text.file(
                Box::new(std::io::Cursor::new(body.to_vec())),
                body.len() as u64,
                addr,
            )
            .expect("file");
        }
        text.finish()
    }

    /// The notice is the text a human reads before approving a target, so it
    /// concatenates every file in order, and never fails on bytes that are not
    /// UTF-8 — a notice that errored out would block the approval rather than
    /// merely look odd.
    #[test]
    fn notice_text_concatenates_every_file_and_survives_binary_bytes() {
        let out = render(
            1 << 20,
            &[
                ("//p:a", b"first\n"),
                ("//p:a", b"second\n"),
                ("//p:b", &[0xff, 0xfe]),
            ],
        );
        assert!(out.starts_with("first\nsecond\n"), "got {out:?}");
        assert!(
            out.contains('\u{fffd}'),
            "non-UTF-8 bytes must render lossily rather than fail: {out:?}"
        );
        assert!(!out.contains("truncated"), "under the cap: {out:?}");
    }

    /// Past the cap no file is read further, and the text says so: how much
    /// there was, and which input to inspect for the rest. A notice exactly at
    /// the cap is whole.
    #[test]
    fn notice_text_stops_at_the_cap_and_says_where_the_rest_is() {
        assert_eq!(
            render(
                10,
                &[
                    ("//p:a", b"0123"),
                    ("//p:b", b"456789abcd"),
                    ("//p:c", b"xyz")
                ]
            ),
            "0123456789\n… notice truncated: 10 of 17 bytes shown; full text: heph inspect outputs //p:b\n"
        );
        assert_eq!(render(4, &[("//p:a", b"0123")]), "0123");
        assert_eq!(
            render(0, &[("//p:a", b"0123")]),
            "… notice truncated: 0 of 4 bytes shown; full text: heph inspect outputs //p:a\n"
        );
    }

    /// A notice input read from a tmp revision is persisted, then found by
    /// the name this version writes: a v3 manifest, not a v2 one that is never
    /// there.
    #[tokio::test]
    async fn approval_persist_origin_v3_revision() {
        use crate::engine::cache_test_support::{addr, test_engine};
        use crate::engine::driver::outputartifact;
        use crate::engine::local_cache::MANIFEST_V3;
        use hcore::hartifactcontent::{Content, Origin};
        use hcore::hasync::StdCancellationToken;

        let (engine, _dir) = test_engine();
        let a = addr("notice");
        let arts = engine
            .cache_locally(
                &StdCancellationToken::new(),
                &a,
                "TMPREV",
                vec![outputartifact::OutputArtifact {
                    group: "out".to_string(),
                    name: "n".to_string(),
                    r#type: outputartifact::Type::Output,
                    content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                        data: b"read me before approving".to_vec(),
                        path: "NOTICE".to_string(),
                        x: false,
                    }),
                    hashout: "hashout-n".to_string(),
                }],
                true,
            )
            .await
            .expect("cache_locally tmp");

        // The origin a notice input records: the artifact's own, which names
        // the tmp revision's `{hashin}_{nanos}` key.
        let origin = arts[0].origin().expect("a cache artifact has an origin");
        let Origin::Cache { revision, .. } = &origin else {
            panic!("a cache artifact's origin is a cache revision: {origin:?}");
        };
        engine
            .persist_origin(&origin, &StdCancellationToken::new())
            .await
            .expect("persist_origin finds the v3 revision");
        assert!(
            engine
                .local_cache
                .exists(&a, revision, MANIFEST_V3)
                .expect("exists"),
            "the revision is durable under its v3 manifest"
        );
    }

    #[test]
    fn a_notice_name_is_the_authors_name_or_the_option() {
        assert_eq!(notice_name("plan", InputOrigin::Deps), Some("plan"));
        assert_eq!(notice_name("", InputOrigin::Tools), Some("tools"));
        // Merged from a dep's `transitive`: the name it joins, if any.
        assert_eq!(notice_name("plan", InputOrigin::Unspecified), Some("plan"));
        assert_eq!(notice_name("", InputOrigin::Unspecified), None);
    }

    /// Decided by the def's entrypoint attribute, whichever driver set it,
    /// and only for a target that requires approval.
    #[test]
    fn a_gated_entrypoint_is_refused_with_what_to_do_instead() {
        let validate = |required: bool, entrypoint: bool| {
            let addr = parse_addr("//p:dev").expect("addr");
            let spec = TargetSpec {
                addr: addr.clone(),
                driver: "any".to_owned(),
                approval: Approval {
                    required,
                    notice: vec![],
                },
                ..Default::default()
            };
            Engine::validate_approval(&spec, &addr, entrypoint, std::iter::empty())
                .map_err(|e| e.to_string())
        };
        assert_eq!(
            validate(true, true),
            Err(
                "`approval` is not accepted on //p:dev, an entrypoint (`entrypoint = True`): \
                 running one never asks. Drop `approval`; to be asked before each run, put it on \
                 a build target with `cache = False` and add that target to the entrypoint's \
                 `deps`"
                    .to_owned()
            )
        );
        assert_eq!(validate(true, false), Ok(()));
        assert_eq!(validate(false, true), Ok(()));
    }

    /// The refusal lists each usable name once, and counts the inputs that
    /// have none.
    #[test]
    fn a_refused_notice_lists_the_names_that_work() {
        let push = parse_addr("//p:push").expect("addr");
        let refused = |names: &[Option<&'static str>]| {
            no_such_notice("diff", &push, names.iter().copied()).to_string()
        };
        assert_eq!(
            refused(&[Some("tools"), None, Some("plan"), Some("plan")]),
            "approval notice `diff` names no input of //p:push; it can name `plan`, `tools`; \
             1 of the target's inputs has no name a notice can use"
        );
        assert_eq!(
            refused(&[None, None]),
            "approval notice `diff` names no input of //p:push; \
             2 of the target's inputs have no name a notice can use"
        );
        assert_eq!(
            refused(&[]),
            "approval notice `diff` names no input of //p:push"
        );
    }
}
