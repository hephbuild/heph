//! The plugins that an engine was built without, because they were refused or
//! failed to load. Only an engine that asks for it leaves plugins out
//! ([`Engine::leave_out_refused_plugins`], [`Engine::leave_out_failed_plugins`]).
//! Any other engine fails its load, with every one of them in its error.

use std::collections::BTreeSet;
use std::path::Path;

use hcore::redact::redact_url;
use hplugin_abi::agree::{Entry, PluginId, Reason, Refused};

use super::failure::EntryFailed;
use crate::engine::Engine;
use crate::engine::plugin_host::PendingPlugin;
use crate::engine::plugin_listing::{HostInfo, hosts_of, shown_base};
use crate::engine::plugin_manifest::{Manifest, ManifestBase, ManifestError};

/// What the manifest of a plugin that is not loaded says of it. Nothing, if the
/// manifest could not be read.
#[derive(Debug, Clone, Default)]
pub struct Said {
    /// Ready to show ([`Manifest::shown_description`]).
    pub description: Option<String>,
    hosts: Vec<HostInfo>,
}

impl Said {
    fn by(manifest: &Manifest) -> Self {
        Self {
            description: manifest.shown_description(),
            hosts: hosts_of(manifest),
        }
    }
}

/// A `plugins:` entry whose plugin is refused with a typed reason: from before
/// the plugin protocol, too new, too old.
#[derive(Debug, Clone)]
pub struct RefusedPlugin {
    pub name: String,
    pub version: Option<String>,
    pub said: Said,
    /// How messages name it, as a loaded plugin's `PluginInfo.source`.
    pub source: String,
    /// Where the config pins its manifest, as [`ManifestBase`] resolved it.
    pub(crate) base: ManifestBase,
    refused: Refused,
}

impl RefusedPlugin {
    pub(crate) fn new(id: &PluginId, base: ManifestBase, refused: Refused) -> Self {
        Self {
            name: id.name.clone(),
            version: id.version.clone(),
            said: Said::default(),
            source: source_of(id),
            base,
            refused,
        }
    }

    /// The plugin of the manifest at `base` that `error` is about, if it is from
    /// before the plugin protocol. For a manifest that no config pins.
    pub fn of_manifest(error: &ManifestError, base: &ManifestBase) -> Option<Self> {
        let entry = match base {
            ManifestBase::Url(_) => Entry::Given,
            ManifestBase::Path(_) => Entry::Path,
        };
        let id = error.built_before()?;
        Some(Self::new(id, base.clone(), id.built_before_protocol(entry)))
    }

    /// The code of the reason, `built_before_protocol`: an open set.
    pub fn reason(&self) -> &'static str {
        self.refused.reason.code()
    }

    /// Whether nothing is known to be wrong with it but that the plugin of its
    /// host is not loaded.
    pub fn is_for_its_host(&self) -> bool {
        self.refused.reason == Reason::HostRefused
    }

    /// The feature the refusal is about, if it is about one.
    pub fn feature(&self) -> Option<&str> {
        self.refused.feature.as_deref()
    }

    /// `heph` or `plugin`: the side whose upgrade helps, if one does.
    pub fn upgrade(&self) -> Option<&'static str> {
        self.refused.upgrade.map(|side| side.word())
    }

    /// What is wrong and what to do, for the user. It names the plugin.
    pub fn message(&self) -> &str {
        &self.refused.message
    }

    /// The url its entry has in the config; `None` for a `path:` entry.
    pub fn url(&self) -> Option<&str> {
        match &self.base {
            ManifestBase::Url(url) => Some(url),
            ManifestBase::Path(_) => None,
        }
    }

    /// Where its manifest is: the path, or the url without userinfo or query.
    pub fn manifest(&self) -> String {
        match &self.base {
            ManifestBase::Url(url) => redact_url(url).into_owned(),
            ManifestBase::Path(path) => path.display().to_string(),
        }
    }

    /// The refusal as an error, still typed.
    pub fn into_error(self) -> anyhow::Error {
        self.refused.into()
    }
}

/// How messages name the plugin `id`, as a loaded one's `PluginInfo.source`.
fn source_of(id: &PluginId) -> String {
    let version = id.version.as_ref().map(|v| format!(" {v}"));
    format!(
        "plugin {:?}{} (manifest {})",
        id.name,
        version.unwrap_or_default(),
        id.manifest.as_deref().unwrap_or_default()
    )
}

/// A `plugins:` entry whose plugin did not load, for a reason that is no typed
/// refusal: its manifest cannot be fetched or read, an option is wrong.
#[derive(Debug)]
pub struct FailedPlugin {
    /// Its name; where its manifest is, if that could not be read and so
    /// nothing names it.
    pub name: String,
    pub version: Option<String>,
    pub said: Said,
    /// How messages name it, as a loaded plugin's `PluginInfo.source`.
    pub source: String,
    /// Where the config pins its manifest; `None` for a builtin.
    base: Option<ManifestBase>,
    why: anyhow::Error,
}

impl FailedPlugin {
    /// The builtin plugin `name`, which could not be applied.
    pub(crate) fn builtin(name: &str, why: anyhow::Error) -> Self {
        Self {
            name: name.to_owned(),
            version: None,
            said: Said::default(),
            source: format!("builtin plugin {name:?}"),
            base: None,
            why,
        }
    }

    /// The plugin whose manifest at `base` could not be read, in the workspace
    /// at `root`.
    pub(crate) fn unread(base: ManifestBase, root: &Path, why: anyhow::Error) -> Self {
        let shown = match &base {
            ManifestBase::Url(url) => redact_url(url),
            ManifestBase::Path(path) => path.to_string_lossy(),
        };
        Self {
            name: shown_base(&base, root),
            version: None,
            said: Said::default(),
            source: format!("manifest {shown}, not read"),
            base: Some(base),
            why,
        }
    }

    /// Why, still typed.
    pub fn why(&self) -> &anyhow::Error {
        &self.why
    }

    /// Why, on one line. A url in it has no userinfo and no query.
    pub fn error(&self) -> String {
        hcore::diagnostic::one_line(&format!("{:#}", self.why))
    }
}

/// Which plugins that do not load are left out of an engine. Any other plugin
/// that does not load fails the engine's load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LeavesOut {
    #[default]
    Nothing,
    /// The refused ones.
    Refused,
    /// The refused ones, and those that fail for any other reason.
    Failed,
}

impl Engine {
    /// After this call, a plugin that is refused is left out and kept in
    /// [`Self::refused_plugins`], and the others load. Only the commands that a
    /// user repairs the config with may call it: to `tool gc`, the targets of
    /// such a plugin would look as if no plugin had them. A `url:` entry with no
    /// checksum is left out too, unread, and kept nowhere. Anything else that is
    /// wrong with a plugin stays an error.
    pub fn leave_out_refused_plugins(&mut self) {
        self.leaves_out = LeavesOut::Refused;
    }

    /// [`Self::leave_out_refused_plugins`], and a plugin that fails for any other
    /// reason is left out too, and kept in [`Self::failed_plugins`]. For the
    /// command that only says which plugins there are.
    pub fn leave_out_failed_plugins(&mut self) {
        self.leaves_out = LeavesOut::Failed;
    }

    /// The plugins left out ([`Self::leave_out_refused_plugins`]).
    pub fn refused_plugins(&self) -> &[RefusedPlugin] {
        &self.refused_plugins
    }

    /// Where the config pins the manifest of `plugin`, as the listing shows
    /// that of a loaded one.
    pub fn refused_plugin_manifest(&self, plugin: &RefusedPlugin) -> String {
        shown_base(&plugin.base, &self.cfg.root)
    }

    /// The plugins left out because they failed
    /// ([`Self::leave_out_failed_plugins`]).
    pub fn failed_plugins(&self) -> &[FailedPlugin] {
        &self.failed_plugins
    }

    /// [`Self::refused_plugin_manifest`] of one that failed; `None` for a builtin.
    pub fn failed_plugin_manifest(&self, plugin: &FailedPlugin) -> Option<String> {
        (plugin.base.as_ref()).map(|base| shown_base(base, &self.cfg.root))
    }

    /// The hosts that a plugin which is not loaded runs on, as its manifest
    /// `said`.
    pub fn hosts_said(&self, said: &Said) -> Vec<HostInfo> {
        let mut hosts = said.hosts.clone();
        self.add_versions(&mut hosts);
        hosts
    }

    /// What a load ends with: every plugin that `not_loaded` holds in one
    /// error, in the config's order. Those that this engine leaves out are no
    /// part of it.
    pub(crate) fn end_load(&mut self, not_loaded: NotLoaded) -> anyhow::Result<()> {
        let NotLoaded {
            mut refused,
            mut failed,
            ..
        } = not_loaded;
        refused.sort_by_key(|(at, _)| *at);
        failed.sort_by_key(|(at, _)| *at);
        let mut errors: Vec<(usize, anyhow::Error)> = Vec::new();
        if self.leaves_out == LeavesOut::Nothing {
            errors.extend((refused.into_iter()).map(|(at, plugin)| (at, plugin.into_error())));
        } else {
            (self.refused_plugins).extend(refused.into_iter().map(|(_, plugin)| plugin));
        }
        if self.leaves_out == LeavesOut::Failed {
            (self.failed_plugins).extend(failed.into_iter().map(|(_, plugin)| plugin));
        } else {
            errors.extend(failed.into_iter().map(|(at, plugin)| (at, plugin.why)));
        }
        errors.sort_by_key(|(at, _)| *at);
        let errors = errors.into_iter();
        all_failures(errors.map(|(at, why)| EntryFailed(at).mark(why)).collect())
    }
}

/// The `plugins:` entries that one load has given up so far, each with its place
/// in the config. The load goes on without them, so that a user hears of all.
#[derive(Default)]
pub(crate) struct NotLoaded {
    /// The plugins among them, as far as their names are known.
    names: BTreeSet<String>,
    refused: Vec<(usize, RefusedPlugin)>,
    failed: Vec<(usize, FailedPlugin)>,
    /// Whether a `url:` entry was left out for having no checksum. Its manifest
    /// was not read, so any missing host may be its plugin's.
    without_checksum: bool,
    /// Whether a manifest could not be read. It may be any plugin's too.
    unread: bool,
}

impl NotLoaded {
    /// The names of the plugins that `engine` was built without.
    pub(crate) fn by(engine: &Engine) -> Self {
        let refused = engine.refused_plugins.iter().map(|p| &p.name);
        let failed = engine.failed_plugins.iter().map(|p| &p.name);
        Self {
            names: refused.chain(failed).cloned().collect(),
            ..Self::default()
        }
    }

    /// Whether `plugin` is one of them. An entry with no checksum is taken to be
    /// any plugin that is asked for.
    pub(crate) fn may_be(&self, plugin: &str) -> bool {
        self.without_checksum || self.names.contains(plugin)
    }

    /// Whether one of them has a manifest that could not be read.
    pub(crate) fn any_unread(&self) -> bool {
        self.unread
    }

    /// An entry is left out for having no checksum.
    pub(crate) fn without_checksum(&mut self) {
        self.without_checksum = true;
    }

    /// The manifest of the entry at `at` says that heph cannot load its plugin.
    pub(crate) fn refused(&mut self, at: usize, plugin: RefusedPlugin) {
        self.names.insert(plugin.name.clone());
        self.refused.push((at, plugin));
    }

    /// The builtin `name`, from the entry at `at`, could not be applied.
    pub(crate) fn builtin(&mut self, at: usize, name: &str, why: anyhow::Error) {
        self.names.insert(name.to_owned());
        self.failed.push((at, FailedPlugin::builtin(name, why)));
    }

    /// The manifest of the entry at `at` was not read, so its plugin is not
    /// known.
    pub(crate) fn unread(
        &mut self,
        at: usize,
        base: ManifestBase,
        root: &Path,
        why: anyhow::Error,
    ) {
        self.unread = true;
        self.failed
            .push((at, FailedPlugin::unread(base, root, why)));
    }

    /// `plugin`, from the entry at `at`, failed for the reason `why`.
    pub(crate) fn plugin(&mut self, at: usize, plugin: &PendingPlugin, why: anyhow::Error) {
        let (id, base) = (plugin.manifest.id(), plugin.base.clone());
        let said = Said::by(&plugin.manifest);
        match why.downcast::<Refused>() {
            Ok(refused) => {
                let plugin = RefusedPlugin::new(&id, base, refused);
                self.refused(at, RefusedPlugin { said, ..plugin });
            }
            Err(why) => {
                self.names.insert(id.name.clone());
                let plugin = FailedPlugin {
                    source: source_of(&id),
                    name: id.name,
                    version: id.version,
                    said,
                    base: Some(base),
                    why,
                };
                self.failed.push((at, plugin));
            }
        }
    }
}

/// Every one of `failed` in one error, so a user hears of all plugins at once.
pub(crate) fn all_failures(mut failed: Vec<anyhow::Error>) -> anyhow::Result<()> {
    match failed.len() {
        0 => Ok(()),
        1 => Err(failed.remove(0)),
        _ => Err(hcore::hmemoizer::MultiError(failed).into()),
    }
}
