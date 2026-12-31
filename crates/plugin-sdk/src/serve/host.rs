//! Serves heph's calls to a host that answers for its guests itself. Each guest is a [`Root`] of its
//! own in this library, over the connection of its host.

use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use super::{CreateCx, Plugin, Root, hello_of};
use anyhow::{Context as _, anyhow, ensure};
use host_api::{
    Adapter, AdapterHost, AdapterInfo, ComponentKind, ComponentParts, Guest, GuestFiles,
    PluginTree, RequiresError,
};
use plugin_abi::agree::PluginId;
use plugin_abi::convert::asset::asset_from_pb;
use plugin_abi::feature::Class;
use plugin_abi::protocol::ops::{host, plugin};
use plugin_abi::protocol::{PluginProtocol, features, pb};
use plugin_abi::session::{self, Cx, Limits, Own, Refs, Remote};
use std::sync::Arc;

pub(super) fn name(adapter: &dyn Adapter) -> String {
    adapter.info().name
}

pub(super) fn serve(adapter: Arc<dyn Adapter>, to: &mut Components<'_>) -> anyhow::Result<()> {
    let (name, host, of) = to.made("host", "info", || {
        let host = AdapterHost::new(adapter)?;
        Ok((host.info().name.clone(), Arc::new(host)))
    })?;
    reads_files(&name, to)?;
    let decl = decl(host.info());
    let host = Held::new(&of, "drop", host);
    let entry = host::Entry::new(name, Served { host, of });
    to.add(decl, &host::ABILITIES, entry.serve(to.features()))
}

/// Fails if heph does not offer the files of plugins: a host reads its guests' files where heph has
/// them.
pub(super) fn reads_files(name: &str, to: &Components<'_>) -> anyhow::Result<()> {
    match to.features().absent(&features::PLUGIN_ASSETS) {
        None => Ok(()),
        Some(absent) => Err(anyhow!(
            "the host `{name}` cannot read a plugin's files: {absent}"
        )),
    }
}

fn decl(info: &AdapterInfo) -> pb::HostDecl {
    let kinds = info.kinds.iter().map(|kind| kind.feature().name.to_owned());
    let kinds = pb::host_decl::KindList {
        names: kinds.collect(),
        ..Default::default()
    };
    // This library writes and reads a guest's messages, as it does its own. So what works for the
    // library works for a guest.
    let carries = features::ALL.iter();
    let carries = carries.filter(|it| matches!(it.class, Class::Link | Class::RaisedLimit));
    pb::HostDecl {
        requires_summary: Some(info.requires_summary.clone()),
        runs: Some(kinds.into()),
        carries: carries.map(|it| it.name.to_owned()).collect(),
        answers_for_guests: Some(true),
        ..Default::default()
    }
}

struct Served {
    host: Held<Arc<AdapterHost>>,
    of: Component,
}

impl host::Host for Served {
    type Abilities = ();

    async fn check_requires(
        &self,
        request: pb::CheckRequiresRequest,
        _: Cx,
    ) -> anyhow::Result<pb::CheckRequiresReply> {
        let plugin = request.plugin.context("CheckRequiresRequest.plugin")?;
        let requires = json(request.requires, "CheckRequiresRequest.requires")?;
        let (host, key) = (self.host.clone(), plugin.clone());
        let check = move || Ok(host.check_requires(&plugin, &requires));
        let said = runtime::waits(&self.of, "check_requires", key, check).await?;
        Ok(pb::CheckRequiresReply {
            answer: Some(answer(said)),
            ..Default::default()
        })
    }

    async fn open(
        &self,
        request: pb::OpenRequest,
        mut refs: Refs,
        _: Cx,
    ) -> anyhow::Result<(pb::OpenReply, Refs)> {
        let heph = refs.take(request.heph).context("heph's end of the guest")?;
        let key = request.plugin.clone().unwrap_or_default();
        // Each guest gets its own `Held`. Otherwise the end of a guest could drop the author's host on
        // a thread of heph.
        let host = Held::new(&self.of, "drop", self.host.clone());
        let of = self.of.clone();
        let opened = move || opened(host, of, request, heph);
        runtime::waits(&self.of, "open", key, opened).await
    }
}

/// Opens the guest without a call to the author's code. The guest's options come with its `create`,
/// which calls the author's `start`.
fn opened(
    host: Held<Arc<AdapterHost>>,
    of: Component,
    mut request: pb::OpenRequest,
    heph: Remote,
) -> anyhow::Result<(pb::OpenReply, Refs)> {
    let theirs = request.hello.take().context("OpenRequest.hello")?;
    let files = files(request)?;
    for (kind, _) in files.keyed_entries() {
        ComponentKind::from_key(kind)
            .with_context(|| format!("this host was built before the kind {kind:?}"))?;
    }
    let name = format!("{} {}", files.name(), files.version());
    let name = name.trim_end().to_owned();
    // The needs are empty: a guest does not need the features that the library needs.
    let own = hello_of(&name, &[]);
    let id = PluginId {
        name,
        ..PluginId::default()
    };
    let build = move |cx: CreateCx| {
        let guest = guest(files.clone(), cx);
        let started = of.calls("start", files.name(), || host.start(guest));
        started.map(components)
    };
    let root = Arc::new(Root::guest(Arc::new(build)));
    let route = move |arrived: session::Arrived<'_>| plugin::route(&root, arrived);
    let limits = Limits::default();
    let answer = session::accept_guest::<PluginProtocol>(&own, &id, &limits, &theirs, heph, route);
    let answer = answer.context("heph's end of the guest")?;
    let mut refs = Refs::default();
    let reply = pb::OpenReply {
        hello: Some(answer.hello),
        root: answer.root.map(|root| refs.push(Own::from(root))),
        ..Default::default()
    };
    Ok((reply, refs))
}

fn guest(files: GuestFiles, cx: CreateCx) -> Guest {
    let CreateCx {
        // `files` already has the name.
        name: _,
        options,
        workspace_root,
        state_dir,
        walk_ignore,
        functions,
        // An adapter does not get these two.
        assets: _,
        heph: _,
    } = cx;
    Guest::new(
        files,
        options,
        workspace_root,
        state_dir,
        walk_ignore,
        functions,
    )
}

/// Turns the components that the author's host made into a [`Plugin`].
fn components(parts: ComponentParts) -> Plugin {
    let ComponentParts {
        drivers,
        functions,
        provider,
        hooks,
        runners,
        presenters,
        credentials,
        sources,
        cache_backends,
    } = parts;
    let mut plugin = Plugin::new().credentials(credentials);
    if let Some(provider) = provider {
        plugin = plugin.provider(provider.into());
    }
    plugin = drivers
        .into_iter()
        .fold(plugin, |to, it| to.driver(it.into()));
    plugin = functions.into_iter().fold(plugin, Plugin::function);
    plugin = hooks.into_iter().fold(plugin, Plugin::hook);
    plugin = runners.into_iter().fold(plugin, Plugin::runner);
    plugin = presenters.into_iter().fold(plugin, Plugin::presenter);
    plugin = sources.into_iter().fold(plugin, Plugin::source);
    cache_backends
        .into_iter()
        .fold(plugin, Plugin::cache_backend)
}

pub(super) fn answer(said: Result<(), RequiresError>) -> pb::check_requires_reply::Answer {
    use pb::check_requires_reply::{Answer, Fits};
    match said {
        Ok(()) => Fits::default().into(),
        Err(RequiresError::Unmet(why)) => Answer::Unmet(why),
        Err(misshapen) => Answer::Misshapen(misshapen.to_string()),
    }
}

pub(super) fn json(text: Option<String>, field: &'static str) -> anyhow::Result<serde_json::Value> {
    serde_json::from_str(&text.context(field)?).context(field)
}

/// Reads the guest's files, entries and `requires` from the request.
pub(super) fn files(request: pb::OpenRequest) -> anyhow::Result<GuestFiles> {
    let entries = request.entries.into_iter().map(|entry| {
        let kind = entry.kind.context("OpenRequest.Entry.kind")?;
        let asset = entry.asset.context("OpenRequest.Entry.asset")?;
        anyhow::Ok(match entry.path {
            None => (kind, asset),
            Some(path) => (kind, format!("{asset}/{path}")),
        })
    });
    let entries = entries.collect::<anyhow::Result<Vec<_>>>()?;
    ensure!(!entries.is_empty(), "OpenRequest.entries is empty");
    let assets = request.assets.into_iter().map(|(name, asset)| {
        let asset = asset_from_pb(asset).with_context(|| format!("the asset {name:?}"))?;
        PluginTree::from_asset(&name, asset)
    });
    GuestFiles::keyed(
        request.plugin.context("OpenRequest.plugin")?,
        request.version.unwrap_or_default(),
        json(request.requires, "OpenRequest.requires")?,
        entries,
        assets.collect::<anyhow::Result<Vec<_>>>()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A feature that is not in the list is off for every guest, and nothing says why. So a new
    /// feature or raised limit must get into the list without a change here.
    #[test]
    fn an_adapter_carries_all_it_knows() {
        let info = AdapterInfo::new(
            "lines",
            &[ComponentKind::Drivers, ComponentKind::CacheBackends],
            "API level 1",
        );
        let decl = decl(&info);
        let [link, raised] = [Class::Link, Class::RaisedLimit].map(|class| {
            let of_it = features::ALL.iter().filter(move |it| it.class == class);
            of_it.map(|it| it.name)
        });
        let mut all: Vec<_> = link.chain(raised).collect();
        all.sort_unstable();
        let mut carries = decl.carries.clone();
        carries.sort_unstable();
        assert_eq!(carries, all);
        for known in ["artifact.local_path", "plugin.assets", "run.attached"] {
            assert!(all.contains(&known), "{known}");
        }

        assert_eq!(decl.requires_summary.as_deref(), Some("API level 1"));
        assert_eq!(decl.answers_for_guests, Some(true));
        let Some(pb::host_decl::Runs::Kinds(kinds)) = decl.runs else {
            panic!("an adapter lists its kinds");
        };
        assert_eq!(
            kinds.names,
            [features::DRIVER.name, features::CACHE_BACKEND.name]
        );
    }
}
