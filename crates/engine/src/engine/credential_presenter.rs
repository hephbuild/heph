//! Credential presenters plugins register, and the host's half of a
//! presentation.
//!
//! A presenter is pure (D25): it renders values — environment, file bytes,
//! shim names, sections of a per-consumer document — and writes nothing. The
//! host checks every name it rendered against the declaration it gave at
//! registration (D20), and only then writes: files at `0600` into the
//! credential's presentation directory (or the declaration's `subdir`), helper
//! shims into the host-owned `bin` directory beside them. Every call into a
//! presenter runs behind [`guarded`], so a panicking presenter fails one
//! presentation, naming itself, rather than the process.
//!
//! Nothing here names a presenter, a wire format or a vendor: the registry is
//! keyed by component (`<plugin>.<local>`, like drivers), and which presenters
//! a presentation calls is the declaration's business.

use crate::engine::credential_store::write_private_file;
use anyhow::Context as _;
use hcore::htvalue::signature::ParamType;
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, CredentialPresenter, MergeRequest, Merged, PresentRequest,
    PresenterDecl, Rendered, Reservations, RespondRequest, check_declaration, check_merged,
    check_rendered, guarded,
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The host-owned directory, under a credential's presentation directory,
/// that helper shims are written into and that goes on the consumer's `PATH`
/// right after its own tools.
pub const SHIM_DIR: &str = "bin";

/// A presenter as the engine holds it: its full component name and the
/// declaration it gave once, at registration, already checked.
pub struct RegisteredPresenter {
    component: String,
    presenter: Arc<dyn CredentialPresenter>,
    decl: PresenterDecl,
}

impl std::fmt::Debug for RegisteredPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredPresenter")
            .field("component", &self.component)
            .field("decl", &self.decl)
            .finish_non_exhaustive()
    }
}

/// A presentation named a presenter no registered plugin provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPresenter {
    /// The component asked for, `<plugin>.<local>`.
    pub component: String,
}

impl std::fmt::Display for UnknownPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no registered plugin provides the credential presenter `{}`",
            self.component
        )
    }
}

impl std::error::Error for UnknownPresenter {}

/// A presentation calls a presenter whose plugin the workspace does not
/// configure (D7): refused before anything is acquired, naming the plugin
/// entry to add. The plugin is the component's prefix, so the engine names it
/// without knowing any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenterPluginMissing {
    /// The credential whose presentation calls it.
    pub credential: String,
    /// The component called, `<plugin>[.<local>]`.
    pub component: String,
    /// The plugin that would provide it.
    pub plugin: String,
}

impl std::fmt::Display for PresenterPluginMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            credential,
            component,
            plugin,
        } = self;
        write!(
            f,
            "credential {credential} presents through `{component}`, the `{plugin}` plugin's \
             presenter, and this workspace does not configure the `{plugin}` plugin: add its \
             entry (`path:` or `url:` of its manifest) to `plugins:` in `.hephconfig`"
        )
    }
}

impl std::error::Error for PresenterPluginMissing {}

/// What one presenter call left behind, once the host wrote it.
#[derive(Debug, Default)]
pub struct PresentedCall {
    /// The environment it rendered.
    pub env: BTreeMap<String, String>,
    /// Files written directly into the presentation directory, name → path:
    /// what a later presenter of the same credential may name with
    /// `${file:…}`. A declaration's `subdir` files are not here.
    pub files: BTreeMap<String, PathBuf>,
    /// The shim directory, when it wrote a shim.
    pub shim_dir: Option<PathBuf>,
    /// The file the mount names as this credential's own netrc.
    pub netrc: Option<PathBuf>,
    /// Its parts of the consumer's merged documents.
    pub sections: Vec<hplugin::credential::ConfigSection>,
}

impl RegisteredPresenter {
    /// `<plugin>.<local>`.
    pub fn component(&self) -> &str {
        &self.component
    }

    /// The declaration, as checked at registration.
    pub fn declaration(&self) -> &PresenterDecl {
        &self.decl
    }

    /// The material fields one presentation with `config` reads (I14):
    /// guarded `requires`.
    pub fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        guarded(&self.component, || self.presenter.requires(config))
    }

    /// Check one presenter call of a declaration at parse and return what it
    /// claims of the presenter on a consumer: guarded `check`.
    pub fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        guarded(&self.component, || self.presenter.check(req))
    }

    /// Render one credential's presentation and write it: guarded `present`,
    /// then [`check_rendered`] against `res`, then files at `0600` under
    /// `req.dir` (or the declared `subdir`), then shims into [`SHIM_DIR`]
    /// calling back `req.helper`. Nothing is written when the check refuses.
    pub fn present(
        &self,
        res: &Reservations,
        req: &PresentRequest,
    ) -> anyhow::Result<PresentedCall> {
        let component = self.component.as_str();
        let rendered: Rendered = guarded(component, || self.presenter.present(req))?;
        check_rendered(component, &self.decl, res, &rendered)?;

        let mut out = PresentedCall {
            env: rendered.env,
            sections: rendered.sections,
            ..PresentedCall::default()
        };
        let files_dir = match &self.decl.subdir {
            Some(sub) => req.dir.join(sub),
            None => req.dir.clone(),
        };
        for (name, body) in &rendered.files {
            let path = files_dir.join(name);
            write_private_file(&path, body).with_context(|| {
                format!(
                    "write `{name}`, presented by `{component}` for {}",
                    req.credential
                )
            })?;
            if self.decl.subdir.is_none() {
                out.files.insert(name.clone(), path);
            }
        }
        if let Some(n) = &rendered.netrc_file {
            out.netrc = Some(files_dir.join(n));
        }
        if !rendered.shims.is_empty() {
            let call = req.helper.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "presenter `{component}` asked for a helper shim, but {} presents no helper",
                    req.credential
                )
            })?;
            let bin = req.dir.join(SHIM_DIR);
            let script = hbuiltins::plugincredential::presenters::shim_script(call);
            for shim in &rendered.shims {
                let path = bin.join(shim);
                write_private_file(&path, script.as_bytes())
                    .with_context(|| format!("write the helper shim `{shim}`"))?;
                make_executable(&path)?;
            }
            out.shim_dir = Some(bin);
        }
        Ok(out)
    }

    /// Merge every part one consumer's credentials rendered for this
    /// presenter and write the result into `req.dir`: guarded `merge`, then
    /// [`check_merged`] against `res`, then the files at `0600`. Returns the
    /// environment every contributing credential carries.
    pub fn merge(
        &self,
        res: &Reservations,
        req: &MergeRequest,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let component = self.component.as_str();
        let merged: Merged = guarded(component, || self.presenter.merge(req))?;
        check_merged(component, &self.decl, res, &merged)?;
        for (name, body) in &merged.files {
            write_private_file(&req.dir.join(name), body)
                .with_context(|| format!("write `{name}`, merged by `{component}`"))?;
        }
        Ok(merged.env)
    }

    /// Answer one helper request: guarded `respond`, refused up front for a
    /// presenter whose declaration answers none. The bytes are the calling
    /// tool's stdout, passed through untouched.
    pub fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let component = self.component.as_str();
        if !self.decl.responds {
            anyhow::bail!("presenter `{component}` answers no helper request");
        }
        guarded(component, || self.presenter.respond(req))
    }
}

/// Every presenter the registered plugins provide, by component, and the
/// reservations their declarations make together.
#[derive(Debug, Default)]
pub struct PresenterRegistry {
    by_name: HashMap<String, Arc<RegisteredPresenter>>,
    res: Reservations,
}

/// One plugin's presenters, named and checked, and the reservations the
/// registry holds once they are in: what [`PresenterRegistry::prepare`]
/// returns and [`PresenterRegistry::insert`] takes.
#[derive(Debug)]
pub(crate) struct PreparedPresenters {
    presenters: Vec<RegisteredPresenter>,
    res: Reservations,
}

impl PreparedPresenters {
    /// Whether the plugin registers no presenter.
    pub(crate) fn is_empty(&self) -> bool {
        self.presenters.is_empty()
    }
}

impl PresenterRegistry {
    /// Name and check one plugin's presenters without registering any: each
    /// becomes `<plugin>.<local>` via `resolve`, its declaration is read once,
    /// a name taken twice (in this plugin or already registered) is refused,
    /// its reservations are added to the registry's, and every declaration —
    /// the registered ones included — is checked against the result, so the
    /// outcome does not depend on the order plugins register in.
    pub(crate) fn prepare(
        &self,
        plugin: &str,
        presenters: Vec<Arc<dyn CredentialPresenter>>,
        resolve: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<PreparedPresenters> {
        let mut out: Vec<RegisteredPresenter> = Vec::with_capacity(presenters.len());
        let mut res = self.res.clone();
        for presenter in presenters {
            let component = resolve(presenter.name())?;
            if out.iter().any(|p| p.component == component) || self.by_name.contains_key(&component)
            {
                anyhow::bail!(
                    "plugin {plugin:?} registers the credential presenter `{component}`, which is \
                     already registered"
                );
            }
            let decl = guarded(&component, || Ok(presenter.declaration()))?;
            res.add(&component, &decl)?;
            out.push(RegisteredPresenter {
                component,
                presenter,
                decl,
            });
        }
        if !out.is_empty() {
            for p in out.iter().chain(self.by_name.values().map(AsRef::as_ref)) {
                check_declaration(&p.component, &p.decl, &res)?;
            }
        }
        Ok(PreparedPresenters {
            presenters: out,
            res,
        })
    }

    /// The type of a presentation's `helper` once `prepared` is registered
    /// too: one shorthand and one helper dict per presenter, each dict
    /// exactly its declared settings ([`hplugin::credential::helper_union`]).
    pub(crate) fn helper_ty_with(&self, prepared: &PreparedPresenters) -> ParamType {
        hplugin::credential::helper_union(
            self.by_name
                .values()
                .map(AsRef::as_ref)
                .chain(&prepared.presenters)
                .map(|p| (p.component.as_str(), p.decl.helper_fields.as_slice())),
        )
    }

    /// Register what [`prepare`](Self::prepare) returned.
    pub(crate) fn insert(&mut self, prepared: PreparedPresenters) {
        let PreparedPresenters { presenters, res } = prepared;
        for p in presenters {
            self.by_name.insert(p.component.clone(), Arc::new(p));
        }
        self.res = res;
    }

    /// The reservations every registered declaration makes together, which
    /// every render and merge is checked against.
    pub fn reservations(&self) -> &Reservations {
        &self.res
    }

    /// Every registered material kind, sorted by name.
    pub fn kinds(&self) -> &[hplugin::credential::source::MaterialKindDecl] {
        self.res.kinds()
    }

    /// The presenter registered as `component`.
    pub fn get(&self, component: &str) -> Result<&Arc<RegisteredPresenter>, UnknownPresenter> {
        self.by_name.get(component).ok_or_else(|| UnknownPresenter {
            component: component.to_string(),
        })
    }

    /// Every registered component, sorted.
    pub fn components(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.by_name.keys().map(String::as_str).collect();
        out.sort_unstable();
        out
    }

    /// Test convenience: a registry holding these plugins' presenters, named
    /// as the engine would name them.
    #[cfg(test)]
    pub(crate) fn with_plugins<'p>(
        plugins: impl IntoIterator<Item = (&'p str, Vec<Arc<dyn CredentialPresenter>>)>,
    ) -> anyhow::Result<Self> {
        let mut r = Self::default();
        for (plugin, presenters) in plugins {
            let prepared = r.prepare(plugin, presenters, |local| {
                Ok(crate::engine::engine::component_name(plugin, local))
            })?;
            r.insert(prepared);
        }
        Ok(r)
    }
}

impl crate::engine::Engine {
    /// The presenter registered as `component`, or [`UnknownPresenter`].
    pub fn presenter(
        &self,
        component: &str,
    ) -> Result<&Arc<RegisteredPresenter>, UnknownPresenter> {
        self.presenters.get(component)
    }

    /// Every registered presenter component, sorted.
    pub fn presenter_components(&self) -> Vec<&str> {
        self.presenters.components()
    }

    /// The host step of one presenter call, as a presentation takes it:
    /// look `component` up, render `req` through it, check what it rendered
    /// against its declaration, and write it under `req.dir`. The callback
    /// argv for a helper shim is `req.helper`.
    pub fn present_through(
        &self,
        component: &str,
        req: &PresentRequest,
    ) -> anyhow::Result<PresentedCall> {
        self.presenter(component)?
            .present(self.presenters.reservations(), req)
    }
}

/// `0700`: a helper shim is run by name, so it must be executable, and it
/// is no one else's.
fn make_executable(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}
