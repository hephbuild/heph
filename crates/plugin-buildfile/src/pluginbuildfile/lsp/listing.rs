//! Package and target listing: through the engine
//! ([`LspEngine::list_packages`], [`LspEngine::list_targets`]), so every
//! provider answers, a package with no BUILD file included. Each answer is
//! cached for a short TTL, and each engine call runs under LSP work-done
//! progress, since a provider's listing can take seconds (`go list`) and the
//! loop answers nothing while it runs.

use hplugin::lsp::LspEngine;
use hplugin::provider::TargetMeta;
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

/// The engine's listings, cached per package (targets) and per directory
/// (packages).
pub(crate) struct Listing {
    engine: Arc<dyn LspEngine>,
    /// The server's runtime, entered around each engine call: the loop's
    /// thread has none of its own, and the engine's walk spawns on it.
    runtime: tokio::runtime::Handle,
    ttl: Duration,
    cache: Mutex<Cache>,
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
    /// The listed targets' metas, by name (only those that declare one);
    /// empty for a package listing.
    metas: Metas,
}

/// Listed targets' metas, by name.
pub(crate) type Metas = Arc<HashMap<String, Arc<TargetMeta>>>;

impl Listing {
    pub(crate) fn new(
        engine: Arc<dyn LspEngine>,
        runtime: tokio::runtime::Handle,
        ttl: Duration,
        progress: Progress,
    ) -> Listing {
        Listing {
            engine,
            runtime,
            ttl,
            cache: Mutex::default(),
            progress,
        }
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }

    /// This listing's progress, leaving none behind: for the listing that
    /// replaces it, so the client's progress tokens never restart.
    pub(crate) fn take_progress(&mut self) -> Progress {
        std::mem::replace(&mut self.progress, Progress::off())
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
                Ok((engine.list_packages(&under)?, HashMap::new()))
            },
        ))
        .names;
        names
            .iter()
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// The target names in `package`, sorted; none when the listing failed.
    pub(crate) fn targets(&self, package: &str) -> Arc<[String]> {
        logged(self.listed(package)).names
    }

    /// The metas of `package`'s listed targets, by name: from the same
    /// listing (and cache) as [`Self::targets`]. None when it failed.
    pub(crate) fn metas(&self, package: &str) -> Metas {
        logged(self.listed(package)).metas
    }

    /// The target names in `package`, sorted, or why the engine could not
    /// list them: for a caller that must tell "no targets" from a failure.
    pub(crate) fn try_targets(&self, package: &str) -> anyhow::Result<Arc<[String]>> {
        Ok(self.listed(package)?.names)
    }

    fn listed(&self, package: &str) -> anyhow::Result<Listed> {
        self.cached(
            |c| &mut c.targets,
            package,
            &format!("Listing //{package}"),
            |engine| {
                let listed = engine.list_targets_meta(package)?;
                let mut metas = HashMap::new();
                let names = listed
                    .into_iter()
                    .map(|t| {
                        if let Some(meta) = t.meta {
                            metas.insert(t.name.clone(), meta);
                        }
                        t.name
                    })
                    .collect();
                Ok((names, metas))
            },
        )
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

    /// A `.star` or config file changed: any package's targets may have.
    pub(crate) fn clear(&self) {
        *self.cache() = Cache::default();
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
        list: impl FnOnce(
            &dyn LspEngine,
        ) -> anyhow::Result<(Vec<String>, HashMap<String, Arc<TargetMeta>>)>,
    ) -> anyhow::Result<Listed> {
        {
            let mut cache = self.cache();
            if let Some(e) = pick(&mut cache).get(key)
                && e.at.elapsed() < self.ttl
            {
                return Ok(Listed {
                    names: Arc::clone(&e.names),
                    metas: Arc::clone(&e.metas),
                });
            }
        }
        let listed = {
            let _work = self.progress.begin(title);
            let _rt = self.runtime.enter();
            list(&*self.engine)
        };
        let (names, metas) = listed?;
        let listed = Listed {
            names: names.into(),
            metas: Arc::new(metas),
        };
        pick(&mut self.cache()).insert(
            key.to_string(),
            Entry {
                at: Instant::now(),
                names: Arc::clone(&listed.names),
                metas: Arc::clone(&listed.metas),
            },
        );
        Ok(listed)
    }
}

/// One cached listing.
#[derive(Clone, Default)]
struct Listed {
    names: Arc<[String]>,
    metas: Metas,
}

/// `listed`, or none when it failed. Completion and the symbols degrade to
/// what the buffer has rather than failing the request, but the error is the
/// only explanation the user will get for a short list: never drop it.
fn logged(listed: anyhow::Result<Listed>) -> Listed {
    listed.unwrap_or_else(|e| {
        tracing::warn!(error = ?e, "lsp: listing failed");
        Listed::default()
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

    /// No progress, ever: for a context without a client, or left behind in
    /// one whose progress moved to its replacement ([`Listing::take_progress`]).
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
