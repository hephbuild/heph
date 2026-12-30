//! `create`'s reply, and what a kind of component needs to come into it.

use super::connection::Connection;
use super::runtime::Component;
use super::{Plugin, driver, host, presenter, provider};
use crate::seam_panic::{self, SeamLabel};
use anyhow::ensure;
use hplugin::function::component_name;
use plugin_abi::ability::Served;
use plugin_abi::feature::{Fallback, Feature, Features, Side};
use plugin_abi::protocol::{features, pb};
use plugin_abi::session::{Answer, Arrived, Cx, Refs};
use std::path::Path;
use std::sync::Arc;

/// The components that `create` answers with. Each kind has a `serve` that adds one.
pub(super) struct Components<'a> {
    plugin: &'a str,
    /// The workspace's root, which heph says once and not with each call.
    pub(super) workspace_root: &'a Path,
    connection: &'a Arc<Connection>,
    cx: &'a Cx,
    refs: Refs,
    served: Vec<pb::Component>,
}

impl Components<'_> {
    /// Which features are on, for the generated `Entry::serve`.
    pub(super) fn features(&self) -> &Features {
        &self.cx.terms().features
    }

    /// The component `name`, as every call to it needs it. `kind` is the word for it in a panic's
    /// message: "provider".
    pub(super) fn component(&self, kind: &'static str, name: &str) -> Component {
        Component::new(self.plugin, kind, name, self.connection)
    }

    /// As [`component`](Self::component), for a kind whose name is what the author's code answers.
    pub(super) fn named(
        &self,
        kind: &'static str,
        name: impl FnOnce() -> anyhow::Result<String>,
    ) -> anyhow::Result<(String, Component)> {
        let (name, (), of) = self.made(kind, "name", || Ok((name()?, ())))?;
        Ok((name, of))
    }

    /// As [`named`](Self::named), where the author's `method` answers more than the name.
    pub(super) fn made<T>(
        &self,
        kind: &'static str,
        method: &str,
        make: impl FnOnce() -> anyhow::Result<(String, T)>,
    ) -> anyhow::Result<(String, T, Component)> {
        let failed = |panic: String| SeamLabel::panicked_unnamed(self.plugin, kind, method, &panic);
        let made = seam_panic::catch(make).map_err(|panic| anyhow::Error::msg(failed(panic)));
        let (name, made) = made??;
        let of = self.component(kind, &name);
        Ok((name, made, of))
    }

    /// Adds what the generated `Entry::serve` of a kind made. `abilities` is that kind's `ABILITIES`.
    pub(super) fn add(
        &mut self,
        decl: impl Into<pb::component::Kind>,
        abilities: &[&'static Feature],
        served: Served<impl Fn(Arrived<'_>) -> Answer + Send + Sync + 'static>,
    ) -> anyhow::Result<()> {
        let line = self.cx.line();
        let own = line.serve_component(abilities, &served.implements, served.route)?;
        self.served.push(pb::Component {
            name: Some(served.name),
            object: Some(self.refs.push(own)),
            implements: served.implements.iter().map(|&n| n.to_owned()).collect(),
            kind: Some(decl.into()),
            ..Default::default()
        });
        Ok(())
    }
}

/// The plugin's components of one kind, and what serves one of them.
///
/// Only the method of [`Plugin`] that adds one names `serve`. So the library of a plugin that has none of
/// a kind has nothing of what serves it: [`reply`] would otherwise bring that for every kind.
pub(super) struct Kind<T> {
    pub(super) built: Vec<T>,
    serve: Option<Serve<T>>,
}

type Serve<T> = fn(T, &mut Components<'_>) -> anyhow::Result<()>;

impl<T> Default for Kind<T> {
    fn default() -> Self {
        Self {
            built: Vec::new(),
            serve: None,
        }
    }
}

impl<T> Kind<T> {
    pub(super) fn add(&mut self, component: T, serve: Serve<T>) {
        self.built.push(component);
        self.serve = Some(serve);
    }

    fn serve(self, to: &mut Components<'_>) -> anyhow::Result<()> {
        let Some(serve) = self.serve else {
            return Ok(());
        };
        self.built.into_iter().try_for_each(|it| serve(it, to))
    }
}

/// Which kinds of component heph has.
struct Kinds<'a> {
    plugin: &'a str,
    /// Of this build, which offers heph every kind that it knows: one that is off is one that heph
    /// lacks. What a host in between lacks nobody tells a plugin, and heph leaves it out itself.
    features: &'a Features,
}

impl Kinds<'_> {
    /// What heph can use of `of_kind`, the plugin's components of one `kind`: all of them, or none. Then
    /// heph's log names each, by the `name` that the author's code may have to say. The kind that a
    /// plugin is not loaded without is an error.
    ///
    /// One that is left out is not asked for its declaration: nothing about it can stop a plugin that
    /// does without it.
    fn usable<T>(
        &self,
        kind: &'static Feature,
        of_kind: Kind<T>,
        name: impl Fn(&T) -> String,
    ) -> anyhow::Result<Kind<T>> {
        if self.features.has(kind) || of_kind.built.is_empty() {
            return Ok(of_kind);
        }
        let Feature {
            name: of, effect, ..
        } = kind;
        let help = Side::Heph.upgrade();
        let why = format!("this heph does not have `{of}`: {effect}; {help}");
        // Few miss what these do, and heph starts the plugin with each command.
        let quiet = [&features::FUNCTION, &features::HOOK].contains(&kind);
        for component in of_kind.built {
            let name = seam_panic::catch(|| name(&component));
            let name = name.map(|name| component_name(self.plugin, &name));
            let name = name.unwrap_or_else(|_| format!("one of {}", self.plugin));
            ensure!(
                kind.fallback != Fallback::Refuse,
                "heph cannot use `{name}`: {why}"
            );
            let plugin = self.plugin;
            if quiet {
                tracing::info!(plugin, component = name, kind = of, "left out: {why}");
            } else {
                tracing::warn!(plugin, component = name, kind = of, "left out: {why}");
            }
            if let Err(panic) = seam_panic::catch(|| drop(component)) {
                tracing::warn!(
                    plugin,
                    component = name,
                    panic,
                    "it panicked as it was let go"
                );
            }
        }
        Ok(Kind::default())
    }
}

/// Everything that `built` has and heph can use, served over the connection of `cx`.
pub(super) fn reply(
    plugin: &str,
    workspace_root: &Path,
    built: Plugin,
    connection: &Arc<Connection>,
    cx: &Cx,
) -> anyhow::Result<(pb::CreateReply, Refs)> {
    let Plugin {
        providers,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        credentials,
        sources,
        backends,
        adapters,
        #[cfg(feature = "unstable-relay")]
        relays,
    } = built;
    let features = &cx.terms().features;
    let on = Kinds { plugin, features };
    // A name is only for heph's log here, of what is left out.
    let providers = on.usable(&features::PROVIDER, providers, |it| {
        provider::name(&**it).unwrap_or_else(|why| format!("a provider ({why:#})"))
    })?;
    let drivers = on.usable(&features::DRIVER, drivers, |it| {
        driver::name(&**it).unwrap_or_else(|why| format!("a driver ({why:#})"))
    })?;
    let functions = on.usable(&features::FUNCTION, functions, |it| it.name.clone())?;
    let hooks = on.usable(&features::HOOK, hooks, |it| it.name())?;
    let runners = on.usable(&features::RUNNER, runners, |it| it.name().to_owned())?;
    let presenters = on.usable(&features::CREDENTIAL_PRESENTER, presenters, |it| {
        it.name().to_owned()
    })?;
    let sources = on.usable(&features::CREDENTIAL_SOURCE, sources, |it| {
        it.name().to_owned()
    })?;
    let backends = on.usable(&features::CACHE_BACKEND, backends, |it| {
        it.name().to_owned()
    })?;
    let adapters = on.usable(&features::HOST, adapters, |it| host::name(&**it))?;
    #[cfg(feature = "unstable-relay")]
    let relays = on.usable(&features::HOST, relays, |it| super::relay::name(&**it))?;
    let mut to = Components {
        plugin,
        workspace_root,
        connection,
        cx,
        refs: Refs::default(),
        served: Vec::new(),
    };
    providers.serve(&mut to)?;
    drivers.serve(&mut to)?;
    functions.serve(&mut to)?;
    hooks.serve(&mut to)?;
    runners.serve(&mut to)?;
    presenters.serve(&mut to)?;
    sources.serve(&mut to)?;
    backends.serve(&mut to)?;
    adapters.serve(&mut to)?;
    #[cfg(feature = "unstable-relay")]
    relays.serve(&mut to)?;
    let reply = pb::CreateReply {
        agreed: Some(cx.line().agreed().to_vec()),
        components: to.served,
        credentials: presenter::declared(&credentials)?.into(),
        ..Default::default()
    };
    Ok((reply, to.refs))
}
