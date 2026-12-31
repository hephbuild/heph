//! Serves a plugin's cache backends to heph.

use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use crate::callback_error::callback_error;
use hplugin::cache_backend::{BackendContext, CacheBackend, CacheBackendFactory};
use hplugin::credential::Material;
use plugin_abi::convert::backend::{
    backend_decl_to_pb, exists_from_pb, exists_reply_to_pb, get_to_file_from_pb,
    get_to_file_reply_to_pb, list_names_from_pb, list_names_reply_to_pb, material_reply_from_pb,
    open_from_pb, open_reply_to_pb, put_from_file_from_pb, put_from_file_reply_to_pb,
    read_small_from_pb, read_small_reply_to_pb, write_small_from_pb, write_small_reply_to_pb,
};
use plugin_abi::convert::credential::material_from_pb;
use plugin_abi::feature::Features;
use plugin_abi::protocol::ops::{backend, backend_cx, backend_instance};
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::future::Future;
use std::sync::Arc;

pub(super) fn serve(
    factory: Arc<dyn CacheBackendFactory>,
    to: &mut Components<'_>,
) -> anyhow::Result<()> {
    let (name, of) = to.named("cache backend", || Ok(factory.name().to_owned()))?;
    let of = of.of_backends();
    let decl = backend_decl_to_pb(&of.declares(|| factory.declaration())?);
    let factory = Held::new(&of, "drop", factory);
    let entry = backend::Entry::new(name, Served { factory, of });
    to.add(decl, &backend::ABILITIES, entry.serve(to.features()))
}

/// A backend, served.
struct Served {
    factory: Held<Arc<dyn CacheBackendFactory>>,
    of: Component,
}

impl backend::Backend for Served {
    type Abilities = ();

    async fn open(
        &self,
        request: pb::BackendOpenRequest,
        mut refs: Refs,
        cx: Cx,
    ) -> anyhow::Result<(pb::BackendOpenReply, Refs)> {
        let features = &cx.terms().features;
        let (position, request) = open_from_pb(request)?;
        let context = Arc::new(Context {
            heph: backend_cx::Handle::new(refs.take(Some(position))?),
            plugin: self.of.plugin.clone(),
            features: cx.line().receiving().features.clone(),
        });
        let (factory, of) = (self.factory.clone(), self.of.clone());
        let body = async move {
            let opened = factory.open(context, request).await?;
            // `Held` closes the cache even if heph has dropped the call in the meantime.
            let cache = Arc::new(Held::new(&of, "close", opened.backend));
            Ok((Instance { cache, of }, opened.remedy))
        };
        let opened = runtime::spawn(&self.of, "open", "", body).await;
        let mut refs = Refs::default();
        let opened = opened.map(|(cache, remedy)| {
            let cache = Arc::new(cache);
            let route = move |arrived: plugin_abi::session::Arrived<'_>| {
                backend_instance::route(&cache, arrived)
            };
            (refs.push(cx.line().serve(route)), remedy)
        });
        Ok((open_reply_to_pb(opened, features), refs))
    }
}

/// What heph gives to an open cache, to use while it is open.
struct Context {
    heph: backend_cx::Handle,
    plugin: Arc<str>,
    features: Features,
}

#[async_trait::async_trait]
impl BackendContext for Context {
    /// Asks heph each time, and keeps nothing of the answer.
    async fn material(&self) -> anyhow::Result<Material> {
        let reply = self.heph.material(Default::default()).await;
        let reply = reply.map_err(|why| callback_error("material", Some(&self.plugin), why))?;
        material_reply_from_pb(reply, &self.features).map(material_from_pb)
    }
}

/// An open cache, served. It stays open until heph has dropped it and its last call has ended. A call
/// that heph drops ends at its next await.
struct Instance {
    cache: Arc<Held<Arc<dyn CacheBackend>>>,
    of: Component,
}

impl Instance {
    fn call<T: Send + 'static>(
        &self,
        op: &'static str,
        body: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    ) -> impl Future<Output = anyhow::Result<T>> + Send {
        runtime::spawn(&self.of, op, "", body)
    }
}

impl backend_instance::BackendInstance for Instance {
    async fn get_to_file(
        &self,
        request: pb::GetToFileRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::GetToFileReply> {
        let (key, dest) = get_to_file_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.get_to_file(&key, &dest).await };
        let written = self.call("get_to_file", body).await;
        Ok(get_to_file_reply_to_pb(written, &cx.terms().features))
    }

    async fn put_from_file(
        &self,
        request: pb::PutFromFileRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::PutFromFileReply> {
        let (key, src) = put_from_file_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.put_from_file(&key, &src).await };
        let stored = self.call("put_from_file", body).await;
        Ok(put_from_file_reply_to_pb(stored, &cx.terms().features))
    }

    async fn read_small(
        &self,
        request: pb::ReadSmallRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::ReadSmallReply> {
        let key = read_small_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.read_small(&key).await };
        let object = self.call("read_small", body).await;
        Ok(read_small_reply_to_pb(object, &cx.terms().features))
    }

    async fn write_small(
        &self,
        request: pb::WriteSmallRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::WriteSmallReply> {
        let (key, content) = write_small_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.write_small(&key, &content).await };
        let stored = self.call("write_small", body).await;
        Ok(write_small_reply_to_pb(stored, &cx.terms().features))
    }

    async fn exists(&self, request: pb::ExistsRequest, cx: Cx) -> anyhow::Result<pb::ExistsReply> {
        let key = exists_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.exists(&key).await };
        let there = self.call("exists", body).await;
        Ok(exists_reply_to_pb(there, &cx.terms().features))
    }

    async fn list_names(
        &self,
        request: pb::ListNamesRequest,
        cx: Cx,
    ) -> anyhow::Result<pb::ListNamesReply> {
        let prefix = list_names_from_pb(request)?;
        let cache = self.cache.clone();
        let body = async move { cache.list_names(&prefix).await };
        let names = self.call("list_names", body).await;
        Ok(list_names_reply_to_pb(names, &cx.terms().features))
    }
}
