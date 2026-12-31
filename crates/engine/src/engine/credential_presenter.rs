//! Credential presenters plugins register, and the host's half of a
//! presentation.
//!
//! A presenter is pure: it renders values and writes nothing. The values are
//! environment, file bytes, shim names and sections of a per-consumer
//! document. The host checks every name it rendered against the declaration it
//! gave at registration, and only then writes. Files go at `0600` into the
//! credential's presentation directory (or the declaration's `subdir`), and
//! helper shims into the host-owned `bin` directory beside them.
//!
//! Every call into a presenter runs behind [`guarded_async`] ([`guarded`] for
//! its declaration). So a presenter that panics fails one presentation, with
//! an error that names the presenter, and not the process.
//!
//! Nothing here names a presenter, a wire format or a vendor. The registry is
//! keyed by component (`<plugin>.<local>`, like drivers), and the declaration
//! says which presenters a presentation calls.

use crate::engine::credential_store::write_private_file;
use crate::engine::plugin_claims::{Claimant, Origin, ReservedClaim};
use anyhow::Context as _;
use hcore::htvalue::signature::ParamType;
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, CredentialPresenter, IdTokenProvider, Material,
    MergeRequest, Merged, PluginCredentialDecl, PresentRequest, PresenterDecl, Rendered,
    Reservations, RespondRequest, check_declaration, check_merged, check_presented, guarded,
    guarded_async,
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
    /// Why its plugin is loaded without its presenters, if it is.
    pub left_out: Option<String>,
}

impl std::fmt::Display for UnknownPresenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no registered plugin provides the credential presenter `{}`",
            self.component
        )?;
        match &self.left_out {
            Some(why) => write!(f, ": {why}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for UnknownPresenter {}

/// A presentation calls a presenter whose plugin the workspace does not
/// configure. It is refused before anything is acquired, naming the plugin
/// entry to add. The plugin is the component's prefix, so the engine names it
/// without knowing any plugin.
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

/// The outputs of one presenter call that depend on its material, as
/// [`RegisteredPresenter::qualify`] found them. A refresh rewrites the files
/// and the sections.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Qualified {
    /// The files, by name, whose bytes depend on the material.
    pub files: std::collections::BTreeSet<String>,
    /// Whether its sections of the consumer's merged documents do.
    pub sections: bool,
    /// The environment variables, by name, whose values do: a snapshot
    /// nothing rewrites. Only filled when the caller asks.
    pub env: std::collections::BTreeSet<String>,
}

impl Qualified {
    /// Nothing in the run's files depends on its material, so there is nothing
    /// to keep for a rewrite. The environment is not counted, since nothing
    /// rewrites it.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && !self.sections
    }
}

#[cfg(test)]
thread_local! {
    /// Dummy renders [`RegisteredPresenter::qualify`] ran on this thread.
    pub(crate) static DUMMY_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The two dummy materials that [`RegisteredPresenter::qualify`] renders with.
/// They have the same field names, files and kind as `material`, and two
/// distinct expiries. A marker, distinct per field and per dummy, replaces each
/// field value. Only for material that has an expiry: the caller checks that
/// first.
pub fn dummy_materials(material: &Material) -> [Material; 2] {
    let dummy = |which: char, expires_at: Option<u64>| Material {
        fields: material
            .fields
            .keys()
            .enumerate()
            .map(|(i, name)| (name.clone(), format!("hephprobe{which}{i}")))
            .collect(),
        files: material.files.clone(),
        expires_at,
        env_digest: None,
        expiry_note: None,
    };
    let at = material.expires_at;
    [
        dummy('a', at),
        dummy('b', at.map(|t| t.checked_add(3600).unwrap_or(t / 2))),
    ]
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

    /// The material fields one presentation with `config` reads: guarded
    /// `requires`.
    pub async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        guarded_async(&self.component, || self.presenter.requires(config)).await
    }

    /// Check one presenter call of a declaration at parse and return what it
    /// claims of the presenter on a consumer: guarded `check`.
    pub async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        guarded_async(&self.component, || self.presenter.check(req)).await
    }

    /// Render one credential's presentation without writing anything:
    /// guarded `present`, then [`check_presented`] against `res`. The host does
    /// no IO in it, so [`qualify`](Self::qualify) can call it with dummy
    /// material.
    pub async fn render(
        &self,
        res: &Reservations,
        req: &PresentRequest,
    ) -> anyhow::Result<Rendered> {
        let component = self.component.as_str();
        let rendered: Rendered = guarded_async(component, || self.presenter.present(req)).await?;
        check_presented(component, &self.decl, res, &rendered, &req.credential)?;
        Ok(rendered)
    }

    /// The directory this presenter's files land in under a credential's
    /// presentation directory `dir`, and its merged files under a consumer's:
    /// `dir` itself, or the declared `subdir`.
    pub fn files_dir(&self, dir: &Path) -> PathBuf {
        match &self.decl.subdir {
            Some(sub) => dir.join(sub),
            None => dir.to_path_buf(),
        }
    }

    /// Write what [`render`](Self::render) returned for `req`: files at
    /// `0600` under `req.dir` (or the declared `subdir`), then shims into
    /// [`SHIM_DIR`] calling back `req.helper`.
    pub fn write_rendered(
        &self,
        req: &PresentRequest,
        rendered: Rendered,
    ) -> anyhow::Result<PresentedCall> {
        let component = self.component.as_str();
        let mut out = PresentedCall {
            env: rendered.env,
            sections: rendered.sections,
            ..PresentedCall::default()
        };
        let files_dir = self.files_dir(&req.dir);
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
    pub async fn merge(
        &self,
        res: &Reservations,
        req: &MergeRequest,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        Ok(self.merge_and_write(res, req).await?.env)
    }

    /// [`merge`](Self::merge), returning the merged files' bytes as well as
    /// the environment: what a rewrite compares the next merge against.
    /// Dropped while the presenter merges, it writes nothing.
    pub async fn merge_and_write(
        &self,
        res: &Reservations,
        req: &MergeRequest,
    ) -> anyhow::Result<Merged> {
        let component = self.component.as_str();
        let merged = self.merge_render(res, req).await?;
        for (name, body) in &merged.files {
            write_private_file(&req.dir.join(name), body)
                .with_context(|| format!("write `{name}`, merged by `{component}`"))?;
        }
        Ok(merged)
    }

    /// Merge without writing: guarded `merge`, then [`check_merged`] against
    /// `res`. The host does no IO in it.
    pub async fn merge_render(
        &self,
        res: &Reservations,
        req: &MergeRequest,
    ) -> anyhow::Result<Merged> {
        let component = self.component.as_str();
        let merged: Merged = guarded_async(component, || self.presenter.merge(req)).await?;
        check_merged(component, &self.decl, res, &merged)?;
        Ok(merged)
    }

    /// Which of one call's outputs depend on its material. It renders `req`
    /// again with each of `dummies` in place of the material. An output
    /// qualifies when it differs between the two renders: a file by its bytes,
    /// the sections as a whole and, with `env`, an environment variable by its
    /// value. A dummy render that fails qualifies everything the real render
    /// (`rendered`) produced. The host does no IO in it.
    ///
    /// Renders nothing when there is nothing to compare: the call rendered no
    /// file and no section, and the caller does not ask for the environment.
    /// That is the common case, a presentation of environment variables only.
    pub async fn qualify(
        &self,
        res: &Reservations,
        req: &PresentRequest,
        rendered: &Rendered,
        dummies: &[Material; 2],
        env: bool,
    ) -> Qualified {
        let env = env && !rendered.env.is_empty();
        if !env && rendered.files.is_empty() && rendered.sections.is_empty() {
            return Qualified::default();
        }
        let render_with = async |m: &Material| {
            #[cfg(test)]
            DUMMY_RENDERS.with(|n| n.set(n.get() + 1));
            let req = PresentRequest {
                material: m.clone(),
                ..req.clone()
            };
            self.render(res, &req).await
        };
        let [a, b] = dummies;
        match (render_with(a).await, render_with(b).await) {
            (Ok(a), Ok(b)) => Qualified {
                files: rendered
                    .files
                    .keys()
                    .filter(|name| a.files.get(*name) != b.files.get(*name))
                    .cloned()
                    .collect(),
                sections: !rendered.sections.is_empty() && a.sections != b.sections,
                env: if env {
                    rendered
                        .env
                        .keys()
                        .filter(|name| a.env.get(*name) != b.env.get(*name))
                        .cloned()
                        .collect()
                } else {
                    std::collections::BTreeSet::new()
                },
            },
            _ => Qualified {
                files: rendered.files.keys().cloned().collect(),
                sections: !rendered.sections.is_empty(),
                env: if env {
                    rendered.env.keys().cloned().collect()
                } else {
                    std::collections::BTreeSet::new()
                },
            },
        }
    }

    /// Answer one helper request: guarded `respond`, refused up front for a
    /// presenter whose declaration answers none. The bytes are the calling
    /// tool's stdout, passed through untouched.
    pub async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let component = self.component.as_str();
        if !self.decl.responds {
            anyhow::bail!("presenter `{component}` answers no helper request");
        }
        guarded_async(component, || self.presenter.respond(req)).await
    }

    /// Judge one request to its listener before any material is fetched for
    /// it: guarded `admit`, refused up front for a presenter whose
    /// declaration has no listener.
    pub async fn admit(
        &self,
        req: &hplugin::credential::ServeRequest,
    ) -> anyhow::Result<hplugin::credential::Admission> {
        let component = self.component.as_str();
        if self.decl.listener.is_none() {
            anyhow::bail!("presenter `{component}` serves no listener");
        }
        guarded_async(component, || self.presenter.admit(req)).await
    }

    /// Answer one request to its listener that `admit` admitted: guarded
    /// `serve`, refused up front for a presenter whose declaration has no
    /// listener.
    pub async fn serve(
        &self,
        req: &hplugin::credential::ServeRequest,
    ) -> anyhow::Result<hplugin::credential::ServeResponse> {
        let component = self.component.as_str();
        if self.decl.listener.is_none() {
            anyhow::bail!("presenter `{component}` serves no listener");
        }
        guarded_async(component, || self.presenter.serve(req)).await
    }
}

/// Every presenter the registered plugins provide, by component, and the
/// reservations their declarations make together.
#[derive(Debug, Default, Clone)]
pub struct PresenterRegistry {
    by_name: HashMap<String, Arc<RegisteredPresenter>>,
    res: Reservations,
    /// Plugin → why it is loaded without its presenters.
    left_out: HashMap<String, String>,
}

/// One plugin's presenters, named and checked: what
/// [`PresenterRegistry::prepare`] returns and [`PresenterRegistry::insert`]
/// takes, of the same registry or of one with fewer plugins in it.
#[derive(Debug, Clone)]
pub(crate) struct PreparedPresenters {
    plugin: String,
    origin: Origin,
    presenters: Vec<Arc<RegisteredPresenter>>,
    /// What the plugin declares as a whole.
    decl: PluginCredentialDecl,
}

impl PreparedPresenters {
    /// Every identity-token provider the plugin declares, for the function
    /// registry, which holds them beside the functions they name.
    pub(crate) fn id_token_providers(&self) -> &[IdTokenProvider] {
        &self.decl.id_token_providers
    }

    /// Each prepared presenter's full component name.
    pub(crate) fn components(&self) -> impl Iterator<Item = &str> {
        self.presenters.iter().map(|p| p.component.as_str())
    }
}

impl PreparedPresenters {
    /// Whether the plugin registers no presenter.
    pub(crate) fn is_empty(&self) -> bool {
        self.presenters.is_empty()
    }

    /// Whether the registry stays as it is with them.
    pub(crate) fn declares_nothing(&self) -> bool {
        self.is_empty() && self.decl.ci_detectors.is_empty()
    }
}

impl PresenterRegistry {
    /// Name and check one plugin's presenters without registering any. Each
    /// becomes `<plugin>.<local>` via `resolve`, and its declaration is read
    /// once. A name taken twice (in this plugin or already registered) is
    /// refused.
    ///
    /// The plugin's reservations are added to the registry's. Every
    /// declaration, the registered ones included, is checked against the
    /// result, so the outcome does not depend on the order plugins register in.
    /// `decl` is what the plugin declares as a whole, presenters or not
    /// ([`PluginCredentialDecl`]): its CI detectors join the reservations.
    ///
    /// A loaded plugin is refused for a variable, a file name or a material
    /// kind that is heph's ([`ReservedClaim`]). Builtins and loaded plugins are
    /// each checked among themselves: where the two clash, the loaded plugin's
    /// claim holds.
    pub(crate) fn prepare<'a>(
        &self,
        by: impl Into<Claimant<'a>>,
        presenters: Vec<Arc<dyn CredentialPresenter>>,
        decl: PluginCredentialDecl,
        resolve: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<PreparedPresenters> {
        let by = by.into();
        let plugin = by.plugin;
        let mut out: Vec<Arc<RegisteredPresenter>> = Vec::with_capacity(presenters.len());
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
            ReservedClaim::check_presenter(by, &component, &decl)?;
            out.push(Arc::new(RegisteredPresenter {
                component,
                presenter,
                decl,
            }));
        }
        let prepared = PreparedPresenters {
            plugin: plugin.to_owned(),
            origin: by.origin,
            presenters: out,
            decl,
        };
        if let Some(res) = self.reservations_with(&prepared)? {
            for p in prepared.presenters.iter().chain(self.by_name.values()) {
                check_declaration(&p.component, &p.decl, &res)?;
            }
        }
        Ok(prepared)
    }

    /// The reservations once `prepared` is registered too. `None` where it has
    /// none to add, as most plugins.
    fn reservations_with(
        &self,
        prepared: &PreparedPresenters,
    ) -> anyhow::Result<Option<Reservations>> {
        if prepared.declares_nothing() {
            return Ok(None);
        }
        let mut res = self.res.clone();
        for p in &prepared.presenters {
            match prepared.origin {
                Origin::Builtin => res.add_own(&p.component, &p.decl)?,
                Origin::Loaded => res.add(&p.component, &p.decl)?,
            }
        }
        res.add_plugin(&prepared.plugin, &prepared.decl)?;
        Ok(Some(res))
    }

    /// The type of a presentation's `helper` once `prepared` is registered
    /// too: one shorthand and one helper dict per presenter, each dict
    /// exactly its declared settings ([`hplugin::credential::helper_union`]).
    pub(crate) fn helper_ty_with(&self, prepared: &PreparedPresenters) -> ParamType {
        hplugin::credential::helper_union(
            self.by_name
                .values()
                .chain(&prepared.presenters)
                .map(|p| (p.component.as_str(), p.decl.helper_fields.as_slice())),
        )
    }

    /// Register what [`prepare`](Self::prepare) returned; its identity-token
    /// providers are for the function registry. What was prepared beside more
    /// plugins than there are here clashes with nothing.
    pub(crate) fn insert(&mut self, prepared: PreparedPresenters) -> anyhow::Result<()> {
        if let Some(res) = self.reservations_with(&prepared)? {
            self.res = res;
        }
        for p in prepared.presenters {
            self.by_name.insert(p.component.clone(), p);
        }
        Ok(())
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
            left_out: self
                .left_out
                .get(crate::engine::engine::plugin_of(component))
                .cloned(),
        })
    }

    /// `plugin` is loaded without its presenters, for the reason `why`.
    pub(crate) fn leave_out(&mut self, plugin: &str, why: String) {
        self.left_out.insert(plugin.to_owned(), why);
    }

    /// Every registered component, sorted.
    pub fn components(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.by_name.keys().map(String::as_str).collect();
        out.sort_unstable();
        out
    }

    /// Test convenience: a registry holding these builtin plugins' presenters,
    /// named as the engine would name them.
    #[cfg(test)]
    pub(crate) fn with_plugins<'p>(
        plugins: impl IntoIterator<Item = (&'p str, Vec<Arc<dyn CredentialPresenter>>)>,
    ) -> anyhow::Result<Self> {
        let mut r = Self::default();
        for (plugin, presenters) in plugins {
            let prepared = r.prepare(
                Claimant::builtin(plugin),
                presenters,
                PluginCredentialDecl::default(),
                |local| Ok(crate::engine::engine::component_name(plugin, local)),
            )?;
            r.insert(prepared)?;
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

    /// What every registered presenter reserved together: each
    /// [`render`](RegisteredPresenter::render) is checked against it.
    pub fn presenter_reservations(&self) -> &Reservations {
        self.presenters.reservations()
    }
}

/// `0700`: a helper shim is run by name, so it must be executable, and only
/// its owner may use it.
fn make_executable(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::credential::source::MaterialKindDecl;
    use hplugin::credential::{CiDetector, EnvName};

    /// A presenter that only declares.
    struct Declares(PresenterDecl);

    #[async_trait::async_trait]
    impl CredentialPresenter for Declares {
        fn name(&self) -> &str {
            "p"
        }

        fn declaration(&self) -> PresenterDecl {
            self.0.clone()
        }

        async fn present(&self, _: &PresentRequest) -> anyhow::Result<Rendered> {
            Ok(Rendered::default())
        }
    }

    fn register<'a>(
        reg: &mut PresenterRegistry,
        by: impl Into<Claimant<'a>>,
        decl: &PresenterDecl,
    ) -> anyhow::Result<()> {
        let by = by.into();
        let prepared = reg.prepare(
            by,
            vec![Arc::new(Declares(decl.clone()))],
            PluginCredentialDecl::default(),
            |local| Ok(crate::engine::engine::component_name(by.plugin, local)),
        )?;
        reg.insert(prepared)
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn sets(name: &str) -> PresenterDecl {
        PresenterDecl {
            env: vec![EnvName::Exact(name.to_owned())],
            ..PresenterDecl::default()
        }
    }

    fn owns_variables(prefix: &str) -> PresenterDecl {
        PresenterDecl {
            env_prefixes: strings(&[prefix]),
            ..PresenterDecl::default()
        }
    }

    /// Every `HEPH_*` variable is heph's, so a later heph can use any of them:
    /// a loaded plugin that claims one is refused, and a builtin is not.
    #[test]
    fn a_loaded_plugin_may_not_claim_a_variable_of_hephs() {
        let mut reg = PresenterRegistry::default();
        for (decl, claimed) in [
            (sets("HEPH_TOKEN"), "HEPH_TOKEN"),
            (owns_variables("HEPH_X_"), "HEPH_X_*"),
            // It covers them all.
            (owns_variables("HE"), "HE*"),
        ] {
            let err = register(&mut reg, "x", &decl).expect_err(claimed);
            assert_eq!(
                err.to_string(),
                format!(
                    "plugin \"x\" cannot be loaded: its credential presenter `x.p` claims the \
                     variable `{claimed}`, and every variable that begins with `HEPH_` is heph's \
                     own. Use a release of \"x\" that claims another name, or remove the plugin \
                     from `plugins:` in `.hephconfig`"
                )
            );
            let mut own = PresenterRegistry::default();
            register(&mut own, Claimant::builtin("x"), &decl).expect("heph's own");
        }
        for near in ["HEPH", "HEPHX_TOKEN", "heph_token", "X_HEPH_TOKEN"] {
            let mut reg = PresenterRegistry::default();
            register(&mut reg, "x", &sets(near)).expect(near);
        }
    }

    /// A loaded plugin is also refused the reserved names of heph's builtins,
    /// in every place that takes a name. A builtin may claim them.
    #[test]
    fn a_loaded_plugin_may_not_claim_a_name_its_builtins_have() {
        let none = PresenterDecl::default;
        let netrc = || strings(&["netrc"]);
        let kind = |name: &str| PresenterDecl {
            kinds: vec![MaterialKindDecl::new(name, &["a"], &[])],
            ..none()
        };
        let cases = [
            (
                PresenterDecl {
                    owned_names: strings(&["NetRC"]),
                    ..none()
                },
                "file name `NetRC`",
            ),
            (
                PresenterDecl {
                    files: netrc(),
                    ..none()
                },
                "file name `netrc`",
            ),
            (
                PresenterDecl {
                    merged_files: netrc(),
                    ..none()
                },
                "file name `netrc`",
            ),
            (
                PresenterDecl {
                    shims: netrc(),
                    ..none()
                },
                "file name `netrc`",
            ),
            (
                PresenterDecl {
                    credential_shims: netrc(),
                    ..none()
                },
                "file name `netrc`",
            ),
            (
                PresenterDecl {
                    subdir: Some("netrc".to_owned()),
                    ..none()
                },
                "file name `netrc`",
            ),
            (kind("bearer"), "material kind `bearer`"),
            (kind("id_token"), "material kind `id_token`"),
            (kind("basic"), "material kind `basic`"),
            (kind("files"), "material kind `files`"),
        ];
        for (decl, claimed) in cases {
            let mut reg = PresenterRegistry::default();
            let err = register(&mut reg, "x", &decl).expect_err(claimed);
            assert_eq!(
                err.to_string(),
                format!(
                    "plugin \"x\" cannot be loaded: its credential presenter `x.p` claims the \
                     {claimed}, which is heph's own. Use a release of \"x\" that claims another \
                     name, or remove the plugin from `plugins:` in `.hephconfig`"
                )
            );
        }
        let mut reg = PresenterRegistry::default();
        register(&mut reg, Claimant::builtin("x"), &kind("bearer")).expect("heph's own");
        // It sets the variable that names a netrc, as heph's own does.
        register(&mut reg, "y", &sets("NETRC")).expect("shared");
    }

    /// When a later heph defines a kind that a loaded plugin also defines, the
    /// kind stays the plugin's, in either order.
    #[test]
    fn a_loaded_plugins_kind_holds_against_a_builtins() {
        let pair = |field: &str| PresenterDecl {
            kinds: vec![MaterialKindDecl::new("pair", &[field], &[])],
            ..PresenterDecl::default()
        };
        let own = (Claimant::builtin("own"), pair("own"));
        let loaded = (Claimant::loaded("x"), pair("theirs"));
        for order in [[&own, &loaded], [&loaded, &own]] {
            let mut reg = PresenterRegistry::default();
            for (by, decl) in order {
                register(&mut reg, *by, decl).expect("both register");
            }
            assert_eq!(reg.kinds(), loaded.1.kinds);
            // The kind has an owner, so the next plugin is refused.
            register(&mut reg, "y", &pair("another")).expect_err("x's");
        }
    }

    /// heph may take a new name that is not reserved: where a loaded plugin
    /// claims it too, that plugin has it and is loaded, in either order.
    #[test]
    fn a_loaded_plugins_claim_holds_against_a_builtins() {
        let owner = PresenterDecl {
            env_prefixes: strings(&["TOOL_"]),
            env: vec![EnvName::Indexed("TOOL_".to_owned())],
            files: strings(&["tool"]),
            owned_names: strings(&["tool"]),
            ..PresenterDecl::default()
        };
        let selects = PresenterDecl {
            content_selectors: strings(&["TOOL_1"]),
            ..PresenterDecl::default()
        };
        let rendered = Rendered {
            env: BTreeMap::from([("TOOL_1".to_owned(), "v".to_owned())]),
            files: BTreeMap::from([("tool".to_owned(), Vec::new())]),
            ..Rendered::default()
        };
        let env = |name: &str| Rendered {
            env: BTreeMap::from([(name.to_owned(), "v".to_owned())]),
            ..Rendered::default()
        };
        let render = |reg: &PresenterRegistry, component: &str, rendered: &Rendered| {
            let decl = reg.get(component).expect("registered").declaration();
            check_presented(component, decl, reg.reservations(), rendered, "//:c")
        };
        let own = Claimant::builtin("own");
        for builtin_first in [true, false] {
            // The same names, and a selector over the plugin's variable.
            for theirs in [&owner, &selects] {
                let mut reg = PresenterRegistry::default();
                if builtin_first {
                    register(&mut reg, own, theirs).expect("the builtin");
                }
                register(&mut reg, "x", &owner).expect("the loaded plugin");
                if !builtin_first {
                    register(&mut reg, own, theirs).expect("the builtin");
                }
                render(&reg, "x.p", &rendered).expect("the claim holds");
            }

            let mut reg = PresenterRegistry::default();
            let plugins = [(own, &owner), (Claimant::loaded("x"), &owner)];
            let (first, second) = if builtin_first { (0, 1) } else { (1, 0) };
            for i in [first, second] {
                register(&mut reg, plugins[i].0, plugins[i].1).expect("both register");
            }
            let err = render(&reg, "own.p", &env("TOOL_1")).expect_err("the plugin's variable");
            assert_eq!(
                err.to_string(),
                "presenter `own.p` sets `TOOL_1`: `TOOL_*` is reserved to `x.p`"
            );
            let file = Rendered {
                files: rendered.files.clone(),
                ..Rendered::default()
            };
            let err = render(&reg, "own.p", &file).expect_err("the plugin's file");
            assert_eq!(
                err.to_string(),
                "presenter `own.p` names the file `tool`, which `x.p` reserves as `tool` in the \
                 presentation directory"
            );
        }
        // Two builtins are both heph's to fix.
        let mut reg = PresenterRegistry::default();
        register(&mut reg, own, &owner).expect("the first");
        register(&mut reg, Claimant::builtin("other"), &owner).expect_err("the second");
    }

    /// A plugin's whole declaration, with no presenter.
    fn register_plugin(
        reg: &mut PresenterRegistry,
        plugin: &str,
        decl: &PluginCredentialDecl,
    ) -> anyhow::Result<()> {
        let prepared = reg.prepare(plugin, Vec::new(), decl.clone(), |_| {
            anyhow::bail!("nothing to name")
        })?;
        reg.insert(prepared)
    }

    /// A plugin with no presenter declares CI detectors and identity-token
    /// providers. Each detector is `<plugin>.<local>`, so two plugins may use
    /// the same local name, in either order. A plugin that declares one name
    /// twice is refused and leaves the registry as it was.
    #[test]
    fn a_plugin_declares_ci_detectors_without_a_presenter() {
        let a = PluginCredentialDecl {
            ci_detectors: vec![CiDetector::new("ci_x", "X_CI")],
            id_token_providers: vec![IdTokenProvider::new("ci_x", "mint")],
        };
        let b = PluginCredentialDecl {
            ci_detectors: vec![CiDetector::new("ci_x", "OTHER_CI")],
            ..PluginCredentialDecl::default()
        };
        for (first, second) in [(("a", &a), ("b", &b)), (("b", &b), ("a", &a))] {
            let mut reg = PresenterRegistry::default();
            register_plugin(&mut reg, first.0, first.1).expect("the first registers");
            register_plugin(&mut reg, second.0, second.1).expect("the second registers");
            assert_eq!(
                reg.reservations()
                    .ci_detectors()
                    .iter()
                    .map(|d| (d.name.as_str(), d.env.as_str()))
                    .collect::<Vec<_>>(),
                [("a.ci_x", "X_CI"), ("b.ci_x", "OTHER_CI")],
                "{} first",
                first.0
            );
            assert!(reg.components().is_empty());
        }
        let twice = PluginCredentialDecl {
            ci_detectors: vec![
                CiDetector::new("ci_x", "X_CI"),
                CiDetector::new("ci_x", "OTHER_CI"),
            ],
            ..PluginCredentialDecl::default()
        };
        let mut reg = PresenterRegistry::default();
        register_plugin(&mut reg, "a", &a).expect("a registers");
        let before = reg.reservations().clone();
        let err = register_plugin(&mut reg, "c", &twice).expect_err("twice is refused");
        assert!(
            format!("{err:#}").contains("`c.ci_x`, which plugin `c` already declares"),
            "{err:#}"
        );
        assert_eq!(reg.reservations(), &before, "unchanged");

        // `prepare` returns the providers for the function registry, with or
        // without presenters. Detectors join the reservations beside a
        // presenter's.
        let reg = PresenterRegistry::default();
        let prepared = reg
            .prepare("a", Vec::new(), a.clone(), |_| anyhow::bail!("nothing"))
            .expect("prepare");
        assert_eq!(prepared.id_token_providers(), a.id_token_providers);
        let prepared = reg
            .prepare(
                "a",
                vec![Arc::new(Declares(PresenterDecl::default()))],
                a.clone(),
                |local| Ok(crate::engine::engine::component_name("a", local)),
            )
            .expect("prepare");
        assert_eq!(prepared.id_token_providers(), a.id_token_providers);
        let mut reg = reg;
        reg.insert(prepared).expect("insert");
        assert_eq!(reg.reservations().ci_detectors().len(), 1);
    }

    /// A clash is refused whichever plugin registers first, naming both
    /// components and what they both claim. A refused prepare leaves the
    /// registry as it was.
    #[test]
    fn a_clash_is_refused_in_either_registration_order() {
        let clashes: [(&str, PresenterDecl, PresenterDecl, &str); 2] = [
            (
                "env prefix overlap",
                PresenterDecl {
                    env_prefixes: vec!["TOOL_".to_string()],
                    ..PresenterDecl::default()
                },
                PresenterDecl {
                    env_prefixes: vec!["TOOL_CONFIG_".to_string()],
                    ..PresenterDecl::default()
                },
                "TOOL_",
            ),
            (
                "kind clash",
                PresenterDecl {
                    kinds: vec![MaterialKindDecl::new("pair", &["a"], &[])],
                    ..PresenterDecl::default()
                },
                PresenterDecl {
                    kinds: vec![MaterialKindDecl::new("pair", &["b"], &[])],
                    ..PresenterDecl::default()
                },
                "`pair`",
            ),
        ];
        for (row, a, b, contested) in &clashes {
            for (first, second) in [(("a", a), ("b", b)), (("b", b), ("a", a))] {
                let mut reg = PresenterRegistry::default();
                register(&mut reg, first.0, first.1).expect("the first registers");
                let before = reg.reservations().clone();
                let err =
                    register(&mut reg, second.0, second.1).expect_err("the second is refused");
                let msg = format!("{err:#}");
                for want in ["`a.p`", "`b.p`", contested] {
                    assert!(
                        msg.contains(want),
                        "{row}, {} first: {want} in {msg}",
                        first.0
                    );
                }
                assert_eq!(reg.components(), [format!("{}.p", first.0)], "{row}");
                assert_eq!(reg.reservations(), &before, "{row}: unchanged");
            }
        }
    }

    /// A plugin with no presenters changes nothing.
    #[test]
    fn a_plugin_without_presenters_changes_nothing() {
        let mut reg = PresenterRegistry::default();
        let decl = PresenterDecl {
            kinds: vec![MaterialKindDecl::new("pair", &["a"], &[])],
            ..PresenterDecl::default()
        };
        register(&mut reg, "a", &decl).expect("register");
        let before = reg.reservations().clone();
        let prepared = reg
            .prepare("b", Vec::new(), PluginCredentialDecl::default(), |_| {
                anyhow::bail!("nothing to name")
            })
            .expect("nothing to check");
        reg.insert(prepared).expect("nothing to add");
        assert_eq!(reg.reservations(), &before);
        assert_eq!(reg.components(), ["a.p"]);
    }
}
