//! Package and target listing: through the engine
//! ([`LspEngine::list_packages`], [`LspEngine::list_targets`]), so every
//! provider answers, a package with no BUILD file included. Each answer is
//! cached for a short TTL, and each engine call runs under LSP work-done
//! progress, since a provider's listing can take seconds (`go list`) and the
//! loop answers nothing while it runs.
//!
//! Also a file's actions, for code lenses and `heph/fileActions`
//! ([`Listing::file_actions`]): [`LspEngine::locate_file`], then the owning
//! package's `heph.source` entries ([`LspEngine::package_entries`]) from the
//! per-package [`Entries`] cache, kept until a change drops them (D14), and
//! rendered against the buffer on every call.

use super::entries::{Clock, ENTRIES_CAP, Entries, Hit};
use anyhow::Context as _;
use hannotations::actions::{FileActions, FileRef, Text, render};
use hplugin::lsp::LspEngine;
use lsp_server::{Message, Notification, Request, RequestId};
use lsp_types::{
    NumberOrString, ProgressParams, ProgressParamsValue, ProgressToken, WorkDoneProgress,
    WorkDoneProgressBegin, WorkDoneProgressCreateParams, WorkDoneProgressEnd,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a listing is reused. Bursts of requests (keystrokes, the document
/// symbols an editor asks for after each edit) within the window are served
/// from the cache; after it, the engine lists again, so a package or target
/// added on disk shows up without restarting the server. A save in a package
/// drops its entries at once ([`Listing::saved`]).
pub(crate) const LISTING_TTL: Duration = Duration::from_secs(2);

/// How the code lenses' entries ([`Entries`]) age.
#[derive(Clone, Debug, Default)]
pub(crate) struct Freshness {
    /// What "resolved at" and "now" are read from.
    pub(crate) clock: Clock,
    /// `Some`: entries expire this long after they were resolved (a client
    /// that cannot register file watchers, so changes it did not save never
    /// reach the server). `None`: only a change drops them.
    pub(crate) expiry: Option<Duration>,
}

/// The engine's listings, cached per package (targets) and per directory
/// (packages), and the code lenses' entries, cached per owning package
/// ([`Entries`]).
pub(crate) struct Listing {
    engine: Arc<dyn LspEngine>,
    /// The server's runtime, entered around each engine call: the loop's
    /// thread has none of its own, and the engine's walk spawns on it.
    runtime: tokio::runtime::Handle,
    ttl: Duration,
    cache: Mutex<Cache>,
    entries: Mutex<Entries>,
    clock: Clock,
    progress: Progress,
}

#[derive(Default)]
struct Cache {
    /// Package listings, keyed by the directory the prefix names (`tools` for
    /// `tools/he`, `` for `li`): every prefix typed in one directory is
    /// answered from one walk.
    packages: HashMap<String, Entry>,
    /// Target names, keyed by package.
    targets: HashMap<String, Entry>,
}

struct Entry {
    at: Instant,
    names: Arc<[String]>,
}

impl Listing {
    pub(crate) fn new(
        engine: Arc<dyn LspEngine>,
        runtime: tokio::runtime::Handle,
        ttl: Duration,
        progress: Progress,
        freshness: Freshness,
    ) -> Listing {
        Listing {
            engine,
            runtime,
            ttl,
            cache: Mutex::default(),
            entries: Mutex::new(Entries::new(ENTRIES_CAP, freshness.expiry)),
            clock: freshness.clock,
            progress,
        }
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }

    /// Package names beginning with `prefix` (no leading `//`), sorted.
    pub(crate) fn packages(&self, prefix: &str) -> Vec<String> {
        let dir = prefix.rsplit_once('/').map_or("", |(dir, _)| dir);
        let names = logged(self.cached(
            |c| &mut c.packages,
            dir,
            &if dir.is_empty() {
                "Listing packages".to_string()
            } else {
                format!("Listing packages under //{dir}")
            },
            |engine| {
                // `dir/` and not `dir`: every prefix keyed here starts with it.
                let under = if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                };
                engine.list_packages(&under)
            },
        ));
        names
            .iter()
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// The target names in `package`, sorted; none when the listing failed.
    pub(crate) fn targets(&self, package: &str) -> Arc<[String]> {
        logged(self.try_targets(package))
    }

    /// The target names in `package`, sorted, or why the engine could not
    /// list them: for a caller that must tell "no targets" from a failure.
    pub(crate) fn try_targets(&self, package: &str) -> anyhow::Result<Arc<[String]>> {
        self.cached(
            |c| &mut c.targets,
            package,
            &format!("Listing //{package}"),
            |engine| engine.list_targets(package),
        )
    }

    /// The actions `path` gets, `buffer` its open text: the one seam code
    /// lenses and `heph/fileActions` resolve through.
    ///
    /// The file's package entries come from the cache ([`Entries`], D14)
    /// when its directory's owner is cached; otherwise the engine resolves
    /// them under progress like a listing, since that lists the file's
    /// ancestor packages (and plugin-go's `get` runs `go list`). A directory
    /// no package owns, and a failed resolution, are cached too, so neither
    /// re-walks on every request; a cached failure is returned as it was
    /// first. The symbol scan and substitution ([`render`]) run on every
    /// call, against the buffer as it is now.
    pub(crate) fn file_actions(
        &self,
        path: &std::path::Path,
        buffer: Option<&[u8]>,
    ) -> anyhow::Result<FileActions> {
        let file = self.engine.locate_file(path, buffer.is_some())?;
        let dir = file.dir();
        let cached = self.entries().get(dir, self.clock.now());
        let entries = match cached {
            Some(Hit::Owned(e)) => Some(e),
            Some(Hit::Unowned) => None,
            Some(Hit::Failed(e)) => return Err(SharedError(e).into()),
            None => {
                let resolved = {
                    let _work = self
                        .progress
                        .begin(&format!("Resolving the actions of {}", file.rel));
                    let _rt = self.runtime.enter();
                    self.engine.package_entries(&file.rel)
                };
                // Timed from when it was resolved: the backstop is 60 s of
                // use, not 60 s minus a slow `go list`.
                let now = self.clock.now();
                match resolved {
                    Ok(Some(e)) => Some(self.entries().insert(dir, e, now)),
                    Ok(None) => {
                        self.entries().insert_unowned(dir, now);
                        None
                    }
                    Err(e) => {
                        let e = self.entries().insert_failed(dir, e, now);
                        return Err(SharedError(e).into());
                    }
                }
            }
        };
        let root = self.engine.root();
        let workspace = root
            .to_str()
            .with_context(|| format!("{}: not a UTF-8 path", root.display()))?;
        let text = match buffer {
            Some(b) => Text::Buffer(b),
            None => Text::Disk(&file.path),
        };
        render(
            &FileRef {
                workspace,
                path: &file.rel,
            },
            entries.as_deref(),
            text,
        )
        .with_context(|| format!("the actions of {}", file.rel))
    }

    /// A file that shapes targets in many packages at once changed (a BUILD
    /// or `.star` file, `.hephconfig`, a Go module file): drop every
    /// package's entries (D14). Whether any were held.
    pub(crate) fn drop_all_entries(&self) -> bool {
        self.entries().drop_all()
    }

    /// Any other file changed, `path` (absolute): drop the entries of the
    /// package owning it (D14). Whether any were held.
    ///
    /// Its directory is located as [`Self::file_actions`] locates it, by
    /// [`LspEngine::locate_file`], so the key dropped is the key cached
    /// however the editor spells the path (through a link to the root, or
    /// the root's canonical form). A path the engine cannot locate (outside
    /// the root, or its directory gone) was never cached under any key:
    /// nothing is dropped.
    pub(crate) fn drop_entries_of(&self, path: &std::path::Path) -> bool {
        match self.engine.locate_file(path, true) {
            Ok(file) => self.entries().drop_file(file.dir()),
            Err(e) => {
                tracing::debug!(error = ?e, path = %path.display(), "lsp: a changed file not located");
                false
            }
        }
    }

    /// How many packages' entries are cached.
    #[cfg(feature = "test-support")]
    pub(crate) fn cached_entries(&self) -> usize {
        self.entries().len()
    }

    /// The entries cache. A panic while it was held left it no worse than
    /// entries a later change drops: a poisoned lock is taken as is.
    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A document in `package` was saved: what is listed there may have
    /// changed, and a new package may have appeared under every directory
    /// above it.
    pub(crate) fn saved(&self, package: &str) {
        let mut cache = self.cache();
        cache.targets.remove(package);
        cache.packages.retain(|dir, _| {
            !(dir.is_empty()
                || package == dir
                || package
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/')))
        });
    }

    /// The cache. A panic while it was held left it no worse than stale
    /// entries, which the TTL replaces: a poisoned lock is taken as is.
    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `key`'s entry in the map `pick` selects, listed by `list` when it is
    /// missing or older than the TTL. A failed listing is not cached: the
    /// next request tries again.
    fn cached(
        &self,
        pick: impl Fn(&mut Cache) -> &mut HashMap<String, Entry>,
        key: &str,
        title: &str,
        list: impl FnOnce(&dyn LspEngine) -> anyhow::Result<Vec<String>>,
    ) -> anyhow::Result<Arc<[String]>> {
        {
            let mut cache = self.cache();
            if let Some(e) = pick(&mut cache).get(key)
                && e.at.elapsed() < self.ttl
            {
                return Ok(Arc::clone(&e.names));
            }
        }
        let listed = {
            let _work = self.progress.begin(title);
            let _rt = self.runtime.enter();
            list(&*self.engine)
        };
        let names: Arc<[String]> = listed?.into();
        pick(&mut self.cache()).insert(
            key.to_string(),
            Entry {
                at: Instant::now(),
                names: Arc::clone(&names),
            },
        );
        Ok(names)
    }
}

/// A failed resolution as the entries cache holds it, returned as itself:
/// its message is the failure's, its causes the failure's causes, so a
/// cached failure reads exactly as the first one did.
#[derive(Debug)]
struct SharedError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        (**self.0).source()
    }
}

/// `listed`, or none when it failed. Completion and the symbols degrade to
/// what the buffer has rather than failing the request, but the error is the
/// only explanation the user will get for a short list: never drop it.
fn logged(listed: anyhow::Result<Arc<[String]>>) -> Arc<[String]> {
    listed.unwrap_or_else(|e| {
        tracing::warn!(error = ?e, "lsp: listing failed");
        Arc::from([])
    })
}

/// Work-done progress (`$/progress`) around each engine listing: the editor's
/// spinner while the loop is busy.
///
/// The token is the request's `workDoneToken` when the client sent one; else,
/// when the client advertised `window.workDoneProgress`, one the server asks
/// it to create (`window/workDoneProgress/create`, whose response the loop
/// ignores); else there is no progress at all.
pub(crate) struct Progress {
    send: Option<Box<dyn Fn(Message) + Send + Sync>>,
    /// The client advertised `window.workDoneProgress`.
    create: bool,
    /// The `workDoneToken` of the request being handled. Its first listing
    /// takes it: a token carries one begin and one end.
    request_token: Mutex<Option<ProgressToken>>,
    next: AtomicU64,
}

impl Progress {
    /// Progress sent through `send`, created by the server when the client
    /// can (`create`).
    pub(crate) fn new(send: impl Fn(Message) + Send + Sync + 'static, create: bool) -> Progress {
        Progress {
            send: Some(Box::new(send)),
            create,
            request_token: Mutex::new(None),
            next: AtomicU64::new(0),
        }
    }

    /// No progress, ever: for a context without a client.
    #[cfg(test)]
    pub(crate) fn off() -> Progress {
        Progress {
            send: None,
            create: false,
            request_token: Mutex::new(None),
            next: AtomicU64::new(0),
        }
    }

    /// The loop starts handling a request that carries `token` (or none).
    pub(crate) fn set_request_token(&self, token: Option<ProgressToken>) {
        *self.request_token.lock().expect("progress token lock") = token;
    }

    /// Begin a unit of work titled `title`; it ends when the guard drops.
    fn begin(&self, title: &str) -> Option<Work<'_>> {
        let send = self.send.as_ref()?;
        let given = self
            .request_token
            .lock()
            .expect("progress token lock")
            .take();
        let token = match given {
            Some(token) => token,
            None if self.create => {
                let n = self.next.fetch_add(1, Ordering::Relaxed);
                let token = NumberOrString::String(format!("heph/listing/{n}"));
                send(Message::Request(Request::new(
                    RequestId::from(format!("heph/progress/{n}")),
                    "window/workDoneProgress/create".to_string(),
                    WorkDoneProgressCreateParams {
                        token: token.clone(),
                    },
                )));
                token
            }
            None => return None,
        };
        let work = Work {
            send: &**send,
            token,
        };
        work.notify(WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: title.to_string(),
            ..WorkDoneProgressBegin::default()
        }));
        Some(work)
    }
}

/// One unit of work in progress; sends its end when dropped.
struct Work<'a> {
    send: &'a (dyn Fn(Message) + Send + Sync),
    token: ProgressToken,
}

impl Work<'_> {
    fn notify(&self, value: WorkDoneProgress) {
        (self.send)(Message::Notification(Notification::new(
            "$/progress".to_string(),
            ProgressParams {
                token: self.token.clone(),
                value: ProgressParamsValue::WorkDone(value),
            },
        )));
    }
}

impl Drop for Work<'_> {
    fn drop(&mut self) {
        self.notify(WorkDoneProgress::End(WorkDoneProgressEnd::default()));
    }
}
