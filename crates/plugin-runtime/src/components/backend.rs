//! A plugin's cache backend, as heph's own [`CacheBackendFactory`], and heph's half of the
//! [`BackendContext`] that each open cache is given.
//!
//! No call here takes a cancellation token. heph drops a call whose answer it does not want, and the
//! plugin is told of that.

use crate::call::{Asked, Caller, Stops, work};
use crate::errors::blanked;
use crate::load::Created;
use crate::logs::shown_on_a_line;
use anyhow::Context as _;
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackend, CacheBackendFactory, OpenRequest, Opened,
};
use hplugin::diagnostic::Stage;
use hplugin::function::component_name;
use plugin_abi::convert::backend::{
    From, backend_decl_from_pb, exists_reply_from_pb, exists_to_pb, get_to_file_reply_from_pb,
    get_to_file_to_pb, list_names_reply_from_pb, list_names_to_pb, material_reply_to_pb,
    open_reply_from_pb, open_to_pb, put_from_file_reply_from_pb, put_from_file_to_pb,
    read_small_reply_from_pb, read_small_to_pb, write_small_reply_from_pb, write_small_to_pb,
};
use plugin_abi::convert::credential::material_to_pb;
use plugin_abi::limits::REMEDY_SHOWN_BYTES;
use plugin_abi::protocol::ops::{backend, backend_cx, backend_instance};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::runtime::Handle;

pub(crate) fn remote(
    created: Created,
    decl: pb::BackendDecl,
) -> anyhow::Result<Arc<dyn CacheBackendFactory>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let component = component_name(&caller.plugin, &name);
    let decl = backend_decl_from_pb(decl)
        .with_context(|| format!("reading the declaration of cache backend `{component}`"))?;
    Ok(Arc::new(Backend {
        handle: backend::Handle::new(remote),
        caller,
        name,
        component,
        decl,
    }))
}

struct Backend {
    // Before `caller`, whose drop can close the connection.
    handle: backend::Handle,
    caller: Caller,
    name: String,
    /// What users call it.
    component: String,
    decl: BackendDecl,
}

/// What `read` makes of a plugin's `reply`. A call can fail in two ways: it gets no answer, or its
/// answer holds a failure. Both become the same kind of error here.
fn read<R, T>(
    caller: &Caller,
    asked: &Asked,
    reply: anyhow::Result<R>,
    read: impl FnOnce(R, From<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let failed = |why| caller.failed_as(why, asked.stopped(), Stage::Run, None);
    let from = From {
        features: &caller.open.line().receiving().features,
        failed: &failed,
    };
    read(reply.map_err(failed)?, from)
}

#[async_trait::async_trait]
impl CacheBackendFactory for Backend {
    fn name(&self) -> &str {
        &self.name
    }

    fn declaration(&self) -> BackendDecl {
        self.decl.clone()
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        // Only the scheme of the address is shown, because the rest may hold a password.
        let opening = format!(
            "cache backend `{}` opening a `{}://` cache",
            self.component,
            req.scheme()
        );
        let stops = Stops::default();
        let asked = stops.begin();
        let slot = Arc::new(Slot(Mutex::new(Some(ctx))));
        // Made before the call, so that an opening that fails or is dropped empties the slot too.
        let closes = Closes(slot.clone());
        let lent = Arc::new(Lent {
            context: slot,
            runtime: self.caller.runtime.clone(),
            stops: stops.clone(),
        });
        let mut refs = Refs::default();
        let line = self.caller.open.line();
        let cx = refs.push(line.serve(move |arrived| backend_cx::route(&lent, arrived)));
        let opened = async {
            let reply = self.handle.open(open_to_pb(cx, req), refs).await;
            read(&self.caller, &asked, reply, |(reply, mut refs), from| {
                let (instance, remedy) = open_reply_from_pb(reply, from)?;
                Ok((refs.take(Some(instance))?, remedy))
            })
        };
        let (cache, remedy) = opened.await.context(opening)?;
        Ok(Opened {
            backend: Arc::new(Cache {
                _closes: closes,
                handle: backend_instance::Handle::new(cache),
                caller: self.caller.clone(),
                stops,
            }),
            remedy: remedy.map(|command| shown_on_a_line(&command, REMEDY_SHOWN_BYTES)),
        })
    }
}

/// heph's context of one cache, until heph closes the cache.
struct Slot(Mutex<Option<Arc<dyn BackendContext>>>);

impl Slot {
    fn get(&self) -> Option<Arc<dyn BackendContext>> {
        let context = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        context.clone()
    }
}

/// Empties the slot when it is dropped, so that heph alone decides how long a plugin has the context.
struct Closes(Arc<Slot>);

impl Drop for Closes {
    fn drop(&mut self) {
        let slot = &self.0.0;
        let context = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        // Dropped after the lock is released: this may be the last reference, and then the drop runs
        // the context's own code.
        drop(context);
    }
}

/// What a cache may ask of heph. A plugin that keeps this gets nothing from it once heph has closed the
/// cache or has stopped opening it.
struct Lent {
    context: Arc<Slot>,
    runtime: Handle,
    stops: Stops,
}

impl backend_cx::BackendCx for Lent {
    async fn material(&self, _: pb::MaterialRequest, cx: Cx) -> anyhow::Result<pb::MaterialReply> {
        let context = self.context.get();
        let context =
            context.context("a cache backend's context was used after its cache was closed");
        let body = async move { material_to_pb(context?.material().await?) };
        let material = self.stops.told(work(&self.runtime, body).await, &cx);
        let features = &cx.terms().features;
        Ok(blanked(|blank| {
            material_reply_to_pb(material, features, blank)
        }))
    }
}

/// An open cache. The plugin closes it when this is dropped.
struct Cache {
    // Before `handle`, so that the plugin can get no credential while it closes the cache.
    _closes: Closes,
    handle: backend_instance::Handle,
    caller: Caller,
    /// Covers what all of its calls ask heph, because they ask through one object.
    stops: Stops,
}

/// The file that an object is written to. It is deleted unless the whole object is in it, whatever
/// ended the call.
struct Dest<'a>(Option<&'a Path>);

impl Drop for Dest<'_> {
    fn drop(&mut self) {
        if let Some(dest) = self.0
            && let Err(error) = std::fs::remove_file(dest)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            let dest = dest.display();
            tracing::warn!(%dest, %error, "a part of an object from a cache stays behind");
        }
    }
}

#[async_trait::async_trait]
impl CacheBackend for Cache {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let request = get_to_file_to_pb(key, dest)?;
        let mut kept = Dest(Some(dest));
        let asked = self.stops.begin();
        let reply = self.handle.get_to_file(request).await;
        let size = read(&self.caller, &asked, reply, get_to_file_reply_from_pb)?;
        if let Some(size) = size {
            let there = std::fs::metadata(dest);
            let there = there.with_context(|| format!("the size of {}", dest.display()))?;
            anyhow::ensure!(
                there.len() == size,
                "plugin `{}` says that it wrote {size} bytes, and the file has {}",
                self.caller.plugin,
                there.len()
            );
        }
        kept.0 = None;
        Ok(size)
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        let asked = self.stops.begin();
        let reply = self.handle.put_from_file(put_from_file_to_pb(key, src)?);
        read(
            &self.caller,
            &asked,
            reply.await,
            put_from_file_reply_from_pb,
        )
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let asked = self.stops.begin();
        let reply = self.handle.read_small(read_small_to_pb(key)?).await;
        read(&self.caller, &asked, reply, read_small_reply_from_pb)
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let asked = self.stops.begin();
        let reply = self.handle.write_small(write_small_to_pb(key, bytes)?);
        read(&self.caller, &asked, reply.await, write_small_reply_from_pb)
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        let asked = self.stops.begin();
        let reply = self.handle.exists(exists_to_pb(key)?).await;
        read(&self.caller, &asked, reply, exists_reply_from_pb)
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let asked = self.stops.begin();
        let reply = self.handle.list_names(list_names_to_pb(prefix)?).await;
        read(&self.caller, &asked, reply, list_names_reply_from_pb)
    }
}
