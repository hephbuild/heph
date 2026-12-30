//! Guest side of the credential seam (ABI 0.25.0): a plugin's presenters and
//! source kinds wrapped as ABI-stable handles for its `PluginComponents`, and
//! the host's source context wrapped back into the `SourceContext` a source
//! is written against.
//!
//! ```ignore
//! PluginComponents {
//!     presenters: named_presenters(my_plugin::presenters()),
//!     ..PluginComponents::empty()
//! }
//! ```
//!
//! Every call is guarded: a panic in plugin code is the call's error, never
//! an unwind across the `extern "C"` frame (an abort of the host). A source's
//! `probe` and `acquire` run on this cdylib's own runtime; whatever they ask
//! of the context (a program lookup, a command) is answered by the host,
//! which runs the command through its exec runner. A source here spawns
//! nothing and reads no environment of its own.

use crate::old_serve::cdylib_runtime_handle;
use crate::seam_panic;
use anyhow::Context as _;
use hplugin::credential::sign_in::state_bytes;
use hplugin::credential::source::{
    ChoiceRequest, Chosen, CommandExit, CommandOutput, CommandRequest, CredentialSource, EnvLookup,
    LoginContext, LoginRequest, MaterialKindDecl, SourceContext,
};
use hplugin::credential::{
    CheckRequest, CredentialPresenter, MergeRequest, PluginCredentialDecl, PresentRequest,
    RespondRequest, ServeRequest,
};
use hplugin_stabby::abi::{
    CONTEXT_CHOICE, CONTEXT_CHOOSE, CONTEXT_ENV, CONTEXT_KINDS, CONTEXT_RESOLVES, CONTEXT_ROOT,
    CONTEXT_RUN_COMMAND, CONTEXT_RUN_INTERACTIVE, CONTEXT_STATE_DIR, CONTEXT_STATE_READ,
    CONTEXT_STATE_REMOVE, CONTEXT_STATE_WRITE, DynCredentialPresenter, DynCredentialSource,
    DynSourceContext, NamedPresenter, NamedSource, PRESENTER_ADMIT, PRESENTER_CHECK,
    PRESENTER_DECLARATION, PRESENTER_MERGE, PRESENTER_PRESENT, PRESENTER_REQUIRES,
    PRESENTER_RESPOND, PRESENTER_SERVE, SOURCE_ACQUIRE, SOURCE_LOGIN, SOURCE_PROBE, SOURCE_SIGN_IN,
    SOURCE_SIGN_IN_STATUS, SOURCE_YIELDS, StableCredentialPresenter, StableCredentialSource,
    StableSourceContextDyn as _,
};
use hplugin_stabby::credential_wire::{self, ERR, OK, Reply};
use hplugin_stabby::vtable::dynify;
use serde::Serialize;
use serde::de::DeserializeOwned;
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `out` as a seam reply: its JSON, or its error.
fn reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| {
        serde_json::to_vec(&v).map_err(|e| anyhow::anyhow!("encoding a credential answer: {e}"))
    });
    match encoded {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => credential_wire::reply(ERR, &plugin_abi::convert_stabby::error_bytes(&e)),
    }
}

fn decode<T: DeserializeOwned>(req: &[u8], what: &str) -> anyhow::Result<T> {
    serde_json::from_slice(req).map_err(|e| anyhow::anyhow!("decoding {what}'s request: {e}"))
}

/// What the plugin declares about credentials as a whole, as
/// `PluginComponents.credential_decl` carries it. A plugin with no presenter
/// may declare CI detectors and identity-token providers too.
pub fn encode_credential_decl(decl: &PluginCredentialDecl) -> anyhow::Result<SVec<u8>> {
    if decl.is_empty() {
        return Ok(SVec::new());
    }
    let bytes = serde_json::to_vec(decl).context("encoding the plugin's credential declaration")?;
    Ok(bytes.into_iter().collect())
}

/// The plugin's presenters, each under the local name it reports.
pub fn named_presenters(
    presenters: impl IntoIterator<Item = Arc<dyn CredentialPresenter>>,
) -> SVec<NamedPresenter> {
    presenters
        .into_iter()
        .map(|p| NamedPresenter {
            name: p.name().into(),
            presenter: make_dyn_presenter(p),
        })
        .collect()
}

/// The plugin's source kinds, each under the local name it reports.
pub fn named_sources(
    sources: impl IntoIterator<Item = Arc<dyn CredentialSource>>,
) -> SVec<NamedSource> {
    sources
        .into_iter()
        .map(|s| NamedSource {
            name: s.name().into(),
            source: make_dyn_source(s),
        })
        .collect()
}

/// One presenter as an ABI-stable handle.
pub fn make_dyn_presenter(presenter: Arc<dyn CredentialPresenter>) -> DynCredentialPresenter {
    dynify(stabby::boxed::Box::new(GuestPresenter { presenter }))
}

/// One source kind as an ABI-stable handle.
pub fn make_dyn_source(source: Arc<dyn CredentialSource>) -> DynCredentialSource {
    dynify(stabby::boxed::Box::new(GuestSource { source }))
}

struct GuestPresenter {
    presenter: Arc<dyn CredentialPresenter>,
}

impl GuestPresenter {
    async fn dispatch(&self, method: u32, req: &[u8]) -> SVec<u8> {
        let p = &self.presenter;
        match method {
            PRESENTER_DECLARATION => reply(Ok(p.declaration())),
            PRESENTER_PRESENT => reply(match decode::<PresentRequest>(req, "present") {
                Ok(r) => p.present(&r).await,
                Err(e) => Err(e),
            }),
            PRESENTER_REQUIRES => reply(match decode::<serde_json::Value>(req, "requires") {
                Ok(c) => p.requires(&c).await,
                Err(e) => Err(e),
            }),
            PRESENTER_CHECK => reply(match decode::<CheckRequest>(req, "check") {
                Ok(r) => p.check(&r).await,
                Err(e) => Err(e),
            }),
            PRESENTER_MERGE => reply(match decode::<MergeRequest>(req, "merge") {
                Ok(r) => p.merge(&r).await,
                Err(e) => Err(e),
            }),
            PRESENTER_RESPOND => reply(match decode::<RespondRequest>(req, "respond") {
                Ok(r) => p.respond(&r).await,
                Err(e) => Err(e),
            }),
            PRESENTER_ADMIT => reply(match decode::<ServeRequest>(req, "admit") {
                Ok(r) => p.admit(&r).await,
                Err(e) => Err(e),
            }),
            PRESENTER_SERVE => reply(match decode::<ServeRequest>(req, "serve") {
                Ok(r) => p.serve(&r).await,
                Err(e) => Err(e),
            }),
            other => reply::<()>(Err(anyhow::anyhow!(
                "presenter `{}` has no method {other} (a host from a newer ABI?)",
                p.name()
            ))),
        }
    }
}

impl StableCredentialPresenter for GuestPresenter {
    /// Synchronous on this seam: the call is driven to its end here, on the
    /// host's thread, with this cdylib's runtime entered for a presenter that
    /// waits on a timer or IO. Every poll is inside the catch. The host
    /// cannot drop a call it has made, so a presenter that waits holds the
    /// host's thread until it answers.
    extern "C" fn invoke(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        seam_panic::catch(|| {
            // A declaration waits on nothing, and is read at load: a plugin
            // that only declares starts no runtime.
            let runtime = (method != PRESENTER_DECLARATION).then(cdylib_runtime_handle);
            let _entered = runtime.as_ref().map(tokio::runtime::Handle::enter);
            hcore::blocking::block_on(self.dispatch(method, &req))
        })
        .unwrap_or_else(|panic| {
            reply::<()>(Err(anyhow::anyhow!(
                "credential presenter `{}` panicked: {panic}",
                self.presenter.name()
            )))
        })
    }
}

struct GuestSource {
    source: Arc<dyn CredentialSource>,
}

/// The host's context handle, owned by one call's future.
struct HostCtx(DynSourceContext);

// SAFETY: the handle is an owned `Box<dyn StableSourceContext + Send + Sync>`
// on the host side; `dynptr!` does not carry the auto traits itself. The
// host's type behind it (`HostSourceContext` in
// `crates/plugin-stabby/src/credential.rs`) is statically asserted `Send +
// Sync` beside its definition, which this side of the seam cannot see.
unsafe impl Send for HostCtx {}
// SAFETY: as above.
unsafe impl Sync for HostCtx {}

/// The host's context, as the `SourceContext` a source is written against.
struct GuestSourceContext {
    host: Arc<HostCtx>,
    root: PathBuf,
    /// Asked for on the first [`kinds`](SourceContext::kinds): most sources
    /// never read them, and the list crosses the seam as JSON.
    kinds: std::sync::OnceLock<Vec<MaterialKindDecl>>,
    /// Asked for on the first [`state_dir`](SourceContext::state_dir), as
    /// `kinds`.
    state_dir: std::sync::OnceLock<Option<PathBuf>>,
}

fn host_answer<T: DeserializeOwned>(bytes: &[u8], what: &str) -> anyhow::Result<T> {
    match credential_wire::decode(bytes) {
        Some(Reply::Ok(json)) => serde_json::from_slice(json)
            .map_err(|e| anyhow::anyhow!("decoding the host's answer to {what}: {e}")),
        Some(Reply::Err(err)) => Err(plugin_abi::convert_stabby::error_from_bytes(
            err,
            hplugin::diagnostic::Stage::Run,
            None,
            None,
        )),
        None => anyhow::bail!("the host sent a malformed answer to {what}"),
    }
}

fn encode<T: Serialize + ?Sized>(value: &T) -> SVec<u8> {
    // Plain data (strings and a duration): encoding it cannot fail.
    SVec::from(serde_json::to_vec(value).unwrap_or_default().as_slice())
}

impl GuestSourceContext {
    fn new(host: DynSourceContext) -> anyhow::Result<Self> {
        let root: String = host_answer(&host.call(CONTEXT_ROOT, SVec::new()), "root")?;
        Ok(Self {
            host: Arc::new(HostCtx(host)),
            root: PathBuf::from(root),
            kinds: std::sync::OnceLock::new(),
            state_dir: std::sync::OnceLock::new(),
        })
    }
}

#[async_trait::async_trait]
impl LoginContext for GuestSourceContext {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        let bytes = self
            .host
            .0
            .invoke(CONTEXT_RUN_INTERACTIVE, encode(&req))
            .await;
        host_answer(&bytes, "run_interactive")
    }

    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        let bytes = self.host.0.invoke(CONTEXT_CHOOSE, encode(&req)).await;
        host_answer(&bytes, "choose")
    }
}

#[async_trait::async_trait]
impl SourceContext for GuestSourceContext {
    fn root(&self) -> &Path {
        &self.root
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        let host = self.host.clone();
        // The host's answer, or nothing: a lookup the host could not make
        // reads as unset, as a variable it does not have would.
        Arc::new(move |name: &str| {
            host_answer(&host.0.call(CONTEXT_ENV, encode(name)), "env")
                .ok()
                .flatten()
        })
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        // A host that cannot answer hands no kinds, as one with none
        // registered does: a source looking one up then fails naming it.
        self.kinds.get_or_init(|| {
            host_answer(&self.host.0.call(CONTEXT_KINDS, SVec::new()), "kinds").unwrap_or_default()
        })
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let bytes = self
            .host
            .0
            .invoke(CONTEXT_RESOLVES, encode(&(program, runner)))
            .await;
        host_answer(&bytes, "resolves")
    }

    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        let bytes = self.host.0.invoke(CONTEXT_RUN_COMMAND, encode(&req)).await;
        host_answer(&bytes, "run_command")
    }

    fn state_dir(&self) -> Option<&Path> {
        // A host that cannot answer keeps no state for this call, as one
        // that has none does.
        self.state_dir
            .get_or_init(|| {
                host_answer::<Option<String>>(
                    &self.host.0.call(CONTEXT_STATE_DIR, SVec::new()),
                    "state_dir",
                )
                .ok()
                .flatten()
                .map(PathBuf::from)
            })
            .as_deref()
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let bytes = self.host.0.invoke(CONTEXT_STATE_READ, encode(rel)).await;
        host_answer::<Option<String>>(&bytes, "state_read")?
            .map(|b64| state_bytes::decode(&b64))
            .transpose()
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let req = encode(&(rel, state_bytes::encode(bytes)));
        let reply = self.host.0.invoke(CONTEXT_STATE_WRITE, req).await;
        host_answer(&reply, "state_write")
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        let bytes = self.host.0.invoke(CONTEXT_STATE_REMOVE, encode(rel)).await;
        host_answer(&bytes, "state_remove")
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        let bytes = self
            .host
            .0
            .invoke(CONTEXT_CHOICE, encode(&(id, scope)))
            .await;
        host_answer(&bytes, "choice")
    }
}

impl GuestSource {
    /// A question [`call`](StableCredentialSource::call) answers.
    async fn answer(&self, method: u32, req: &[u8]) -> SVec<u8> {
        let s = &self.source;
        match method {
            SOURCE_YIELDS => reply(
                match decode::<(serde_json::Value, Vec<MaterialKindDecl>)>(req, "yields") {
                    Ok((config, kinds)) => s.yields(&config, &kinds).await,
                    Err(e) => Err(e),
                },
            ),
            SOURCE_SIGN_IN => reply(match decode::<serde_json::Value>(req, "sign_in") {
                Ok(config) => s.sign_in_decl(&config).await,
                Err(e) => Err(e),
            }),
            other => reply::<()>(Err(anyhow::anyhow!(
                "source `{}` has no synchronous method {other}",
                s.name()
            ))),
        }
    }
}

impl StableCredentialSource for GuestSource {
    /// Driven to its end on the host's thread, as a presenter's call is
    /// ([`GuestPresenter::invoke`](StableCredentialPresenter::invoke)).
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        seam_panic::catch(|| {
            let runtime = cdylib_runtime_handle();
            let _entered = runtime.enter();
            hcore::blocking::block_on(self.answer(method, &req))
        })
        .unwrap_or_else(|panic| {
            reply::<()>(Err(anyhow::anyhow!(
                "credential source `{}` panicked: {panic}",
                self.source.name()
            )))
        })
    }

    extern "C" fn invoke<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        ctx: DynSourceContext,
    ) -> DynFuture<'a, SVec<u8>> {
        let source = Arc::clone(&self.source);
        let ctx = HostCtx(ctx);
        let body = async move {
            let ctx = GuestSourceContext::new(ctx.0)?;
            if method == SOURCE_LOGIN {
                let (config, login_req) =
                    decode::<(serde_json::Value, LoginRequest)>(&req, "login")?;
                let sign_in = source.sign_in().ok_or_else(|| {
                    anyhow::anyhow!("source `{}` does not sign in itself", source.name())
                })?;
                return serde_json::to_vec(&sign_in.login(&ctx, &config, login_req).await?)
                    .map_err(anyhow::Error::from);
            }
            let config = decode::<serde_json::Value>(&req, "a source call")?;
            match method {
                SOURCE_PROBE => serde_json::to_vec(&source.probe(&ctx, &config).await?)
                    .map_err(anyhow::Error::from),
                SOURCE_ACQUIRE => serde_json::to_vec(&source.acquire(&ctx, &config).await?)
                    .map_err(anyhow::Error::from),
                SOURCE_SIGN_IN_STATUS => {
                    let sign_in = source.sign_in().ok_or_else(|| {
                        anyhow::anyhow!("source `{}` does not sign in itself", source.name())
                    })?;
                    serde_json::to_vec(&sign_in.status(&ctx, &config).await?)
                        .map_err(anyhow::Error::from)
                }
                other => anyhow::bail!("source `{}` has no method {other}", source.name()),
            }
        };
        let name = self.source.name().to_owned();
        let fut = crate::old_serve::spawn_credential_call(body, name);
        dynify(stabby::boxed::Box::new(fut))
    }
}

/// The reply of a finished source call, its answer already JSON.
pub(crate) fn source_reply(out: anyhow::Result<Vec<u8>>) -> SVec<u8> {
    match out {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => credential_wire::reply(ERR, &plugin_abi::convert_stabby::error_bytes(&e)),
    }
}

#[cfg(test)]
mod tests {
    //! Round trips through the seam in one process: each presenter and source
    //! wrapped as the guest exports it, then as the host loads it
    //! (`hplugin_stabby::credential`), and every answer compared with the
    //! same call made directly. The host end's own cases (a lookup inside its
    //! poll, a context kept past its call) are tested in `hplugin_stabby`.
    use super::*;
    use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
    use hplugin::credential::source::{Acquired, ProbeOutcome, Yield};
    use hplugin::credential::{
        AcceptedField, Admission, Claim, ConfigSection, EnvName, HelperCall, Material, MergePart,
        Merged, PresenterDecl, Rendered, ServeResponse,
    };
    use hplugin_stabby::abi::{
        StableCredentialPresenterDyn as _, StableCredentialSourceDyn as _, StableSourceContext,
    };
    use hplugin_stabby::credential::{PluginPresenter, PluginSource};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use std::time::Duration;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// Every answer a function of every request field, so a field lost or
    /// altered on the way shows up as a difference.
    struct EchoPresenter;

    #[async_trait::async_trait]
    impl hplugin::credential::CredentialPresenter for EchoPresenter {
        fn name(&self) -> &str {
            "echo"
        }

        fn declaration(&self) -> PresenterDecl {
            PresenterDecl {
                env: vec![
                    EnvName::Exact("ECHO_TOKEN".to_owned()),
                    EnvName::Exact("MERGED_DIR".to_owned()),
                ],
                files: vec!["echo.cfg".to_owned()],
                config_keys: vec!["profile".to_owned()],
                merged_files: vec!["merged.cfg".to_owned()],
                accepts: vec![AcceptedField {
                    name: "token".to_owned(),
                    spellings: vec!["token".to_owned(), "TOKEN".to_owned()],
                    required: true,
                    hint: None,
                }],
                responds: true,
                reads_request: true,
                ..PresenterDecl::default()
            }
        }

        async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
            let token = req.material.fields.get("token").context("no token")?;
            let file = format!(
                "{} {} {} {:?} {:?} {:?} {:?}",
                req.credential,
                req.package,
                req.config,
                req.dir,
                req.files,
                req.helper,
                req.material.expires_at
            );
            Ok(Rendered {
                env: BTreeMap::from([("ECHO_TOKEN".to_owned(), token.clone())]),
                files: BTreeMap::from([("echo.cfg".to_owned(), file.into_bytes())]),
                shims: Vec::new(),
                sections: vec![ConfigSection {
                    claims: vec![req.credential.clone()],
                    entries: req.deferred.clone().into_iter().collect(),
                }],
                netrc_file: None,
            })
        }

        async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
            // One claim per template, carrying every request field.
            Ok(req
                .env
                .iter()
                .chain(&req.files)
                .map(|(name, template)| Claim {
                    key: format!("{} {name}", req.credential),
                    label: template.clone(),
                    clash: req.config.to_string(),
                })
                .collect())
        }

        async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
            let fields = config["fields"].as_array().context("no `fields`")?;
            Ok(fields
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|f| AcceptedField {
                    name: f.to_owned(),
                    spellings: vec![f.to_owned()],
                    required: f != "optional",
                    // The hint crosses the seam with the field.
                    hint: (f == "optional").then(|| "or set `optional`".to_owned()),
                })
                .collect())
        }

        async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
            let doc: String = req
                .parts
                .iter()
                .flat_map(|p| p.sections.iter().map(move |s| (&p.credential, s)))
                .map(|(c, s)| format!("[{c} {:?}] {:?}\n", s.claims, s.entries))
                .collect();
            Ok(Merged {
                files: BTreeMap::from([("merged.cfg".to_owned(), doc.into_bytes())]),
                env: BTreeMap::from([("MERGED_DIR".to_owned(), req.dir.display().to_string())]),
            })
        }

        async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
            if req.operation.as_deref() == Some("erase") {
                anyhow::bail!("echo cannot erase");
            }
            let mut out = format!(
                "{:?} {} {:?} {:?}",
                req.operation,
                req.stdin,
                req.material.fields.get("token"),
                req.config
            )
            .into_bytes();
            // Not UTF-8: the bytes must cross as bytes.
            out.extend_from_slice(&[0xff, 0x00, 0xfe]);
            Ok(out)
        }

        /// Admits a request carrying `x-flavor`, refuses one without it with
        /// an answer echoing what it was handed.
        async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
            if req.headers.contains_key("x-flavor") {
                return Ok(Admission::Admit);
            }
            let mut body = format!("{} {} {}", req.method, req.path, req.secret).into_bytes();
            body.extend_from_slice(&req.body);
            Ok(Admission::Refuse(ServeResponse {
                status: 401,
                headers: vec![("x-refused".to_owned(), "1".to_owned())],
                body,
            }))
        }

        async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
            let mut body = format!(
                "{} {} {:?} {:?} {} {:?} {:?} {}",
                req.method,
                req.path,
                req.query,
                req.headers,
                req.secret,
                req.material.as_ref().and_then(|m| m.fields.get("token")),
                req.material_error,
                req.config
            )
            .into_bytes();
            body.extend_from_slice(&req.body);
            body.extend_from_slice(&[0xff, 0x00]);
            Ok(ServeResponse {
                status: 418,
                headers: vec![("x-echo".to_owned(), "1".to_owned())],
                body,
            })
        }
    }

    struct PanickingPresenter;

    #[async_trait::async_trait]
    impl hplugin::credential::CredentialPresenter for PanickingPresenter {
        fn name(&self) -> &str {
            "boom"
        }
        fn declaration(&self) -> PresenterDecl {
            PresenterDecl::default()
        }
        async fn present(&self, _: &PresentRequest) -> anyhow::Result<Rendered> {
            panic!("presenter blew up")
        }
    }

    fn material() -> Material {
        Material {
            fields: BTreeMap::from([
                ("token".to_owned(), "s3cr3t \u{e9}\n\"quoted\"".to_owned()),
                ("user".to_owned(), "me".to_owned()),
            ]),
            files: BTreeMap::from([("key".to_owned(), PathBuf::from("/store/key"))]),
            expires_at: Some(1_900_000_000),
            env_digest: None,
            expiry_note: None,
        }
    }

    fn present_request() -> PresentRequest {
        PresentRequest {
            credential: "//auth:registry".to_owned(),
            package: "auth".to_owned(),
            material: material(),
            config: serde_json::json!({"profile": "dev", "n": 3, "nested": [true, null]}),
            deferred: BTreeMap::from([("//auth:host".to_owned(), "example.test".to_owned())]),
            dir: PathBuf::from("/present/registry"),
            files: BTreeMap::from([("key".to_owned(), PathBuf::from("/present/key"))]),
            helper: Some(HelperCall {
                command: PathBuf::from("/bin/heph"),
                args: vec!["auth".to_owned(), "helper".to_owned()],
            }),
            listener: Some(hplugin::credential::ListenerHandle {
                address: "127.0.0.1:1".to_owned(),
                secret: "s3cret".to_owned(),
            }),
            credential_shims: BTreeMap::new(),
        }
    }

    fn respond_request(operation: &str) -> RespondRequest {
        RespondRequest {
            operation: Some(operation.to_owned()),
            stdin: "https://example.test\n".to_owned(),
            material: material(),
            config: Some(serde_json::json!({"host": "example.test"})),
        }
    }

    fn loaded(p: Arc<dyn hplugin::credential::CredentialPresenter>) -> PluginPresenter {
        let name = p.name().to_owned();
        PluginPresenter::new("test", name, make_dyn_presenter(p)).expect("load")
    }

    #[test]
    fn every_presenter_method_round_trips_to_the_direct_answer() {
        let direct = EchoPresenter;
        let host = loaded(Arc::new(EchoPresenter));

        assert_eq!(host.name(), "echo");
        assert_eq!(host.declaration(), direct.declaration());

        let req = present_request();
        assert_eq!(host.present(&req).unwrap(), direct.present(&req).unwrap());

        let config = serde_json::json!({"fields": ["token", "optional"]});
        assert_eq!(
            host.requires(&config).unwrap(),
            direct.requires(&config).unwrap()
        );

        let check = CheckRequest {
            credential: "//auth:registry".to_owned(),
            config: serde_json::json!({"profile": "dev"}),
            env: BTreeMap::from([("ECHO_TOKEN".to_owned(), "${token}".to_owned())]),
            files: BTreeMap::from([("echo.cfg".to_owned(), "t=${token}\n".to_owned())]),
        };
        let claims = host.check(&check).unwrap();
        assert_eq!(claims.len(), 2, "{claims:?}");
        assert_eq!(claims, direct.check(&check).unwrap());

        let rendered = direct.present(&req).unwrap();
        let merge = MergeRequest {
            dir: PathBuf::from("/present/consumer"),
            parts: vec![
                MergePart {
                    credential: "//auth:registry".to_owned(),
                    sections: rendered.sections.clone(),
                },
                MergePart {
                    credential: "//auth:other".to_owned(),
                    sections: vec![ConfigSection {
                        claims: vec!["other".to_owned()],
                        entries: vec![("k".to_owned(), "v".to_owned())],
                    }],
                },
            ],
        };
        assert_eq!(host.merge(&merge).unwrap(), direct.merge(&merge).unwrap());

        let get = respond_request("get");
        assert_eq!(host.respond(&get).unwrap(), direct.respond(&get).unwrap());

        let serve = ServeRequest {
            method: "GET".to_owned(),
            path: "/a/b".to_owned(),
            query: Some("x=1".to_owned()),
            headers: BTreeMap::from([("x-flavor".to_owned(), "f".to_owned())]),
            body: vec![0xfe, b'=', 0x00],
            secret: "s3cret".to_owned(),
            material: Some(material()),
            material_error: None,
            config: serde_json::json!({"email": "e"}),
        };
        let answered = host.serve(&serve).unwrap();
        assert_eq!(answered.status, 418);
        assert_eq!(answered, direct.serve(&serve).unwrap());

        let judged = ServeRequest {
            material: None,
            ..serve.clone()
        };
        assert_eq!(host.admit(&judged).unwrap(), Admission::Admit);
        let stranger = ServeRequest {
            headers: BTreeMap::new(),
            ..judged
        };
        let refused = host.admit(&stranger).unwrap();
        assert!(
            matches!(&refused, Admission::Refuse(r) if r.status == 401),
            "{refused:?}"
        );
        assert_eq!(refused, direct.admit(&stranger).unwrap());
    }

    #[test]
    fn a_presenter_error_crosses_as_its_message() {
        let host = loaded(Arc::new(EchoPresenter));
        let err = host.respond(&respond_request("erase")).unwrap_err();
        assert!(format!("{err:#}").contains("echo cannot erase"), "{err:#}");
        // A request the presenter refuses: no token in the material.
        let mut req = present_request();
        req.material.fields.clear();
        let err = host.present(&req).unwrap_err();
        assert!(format!("{err:#}").contains("no token"), "{err:#}");
    }

    #[test]
    fn a_presenter_panic_is_the_calls_error() {
        let host = loaded(Arc::new(PanickingPresenter));
        let err = host.present(&present_request()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("panicked"), "{msg}");
        assert!(msg.contains("presenter blew up"), "{msg}");
        // The handle is still usable after the panic.
        assert_eq!(host.declaration(), PresenterDecl::default());
    }

    /// Waits on this runtime's timer, then answers, or panics on `boom`.
    struct WaitingPresenter;

    #[async_trait::async_trait]
    impl hplugin::credential::CredentialPresenter for WaitingPresenter {
        fn name(&self) -> &str {
            "waits"
        }
        fn declaration(&self) -> PresenterDecl {
            PresenterDecl::default()
        }
        async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(req.package != "boom", "presenter blew up after waiting");
            Ok(Rendered {
                env: BTreeMap::from([("P".to_owned(), req.package.clone())]),
                ..Rendered::default()
            })
        }
    }

    /// The host's call is answered in place, so a presenter that waits runs
    /// on the guest's own runtime: from a thread with none, and from a
    /// worker of the host's. A panic at a later poll is the call's error.
    #[test]
    fn a_presenter_that_waits_answers_across_the_seam() {
        let host = Arc::new(loaded(Arc::new(WaitingPresenter)));
        let ask = |host: &PluginPresenter| {
            let ok = host.present(&present_request()).expect("answers");
            assert_eq!(ok.env.get("P").map(String::as_str), Some("auth"));
            let mut req = present_request();
            req.package = "boom".to_owned();
            let msg = format!("{:#}", host.present(&req).unwrap_err());
            assert!(msg.contains("presenter blew up after waiting"), "{msg}");
        };
        ask(&host);
        rt().block_on(async {
            let host = Arc::clone(&host);
            tokio::spawn(async move { ask(&host) }).await.expect("join");
        });
    }

    /// A cdylib presenter that does not implement `admit` admits nothing
    /// across the seam either: the trait's default error reaches the host.
    #[test]
    fn a_presenter_without_admit_refuses_across_the_seam() {
        let host = loaded(Arc::new(PanickingPresenter));
        let req = ServeRequest {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: None,
            headers: BTreeMap::new(),
            body: Vec::new(),
            secret: "s".to_owned(),
            material: None,
            material_error: None,
            config: serde_json::Value::Null,
        };
        let msg = format!("{:#}", host.admit(&req).unwrap_err());
        assert!(msg.contains("admits no listener request"), "{msg}");
    }

    /// A reply's error, as the host reads it.
    fn reply_error(reply: &[u8]) -> String {
        match credential_wire::decode(reply) {
            Some(Reply::Err(err)) => format!(
                "{:#}",
                plugin_abi::convert_stabby::error_from_bytes(
                    err,
                    hplugin::diagnostic::Stage::Run,
                    None,
                    None
                )
            ),
            other => panic!("expected an error reply, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_presenter_method_is_an_error_naming_it() {
        let handle = make_dyn_presenter(Arc::new(EchoPresenter));
        let msg = reply_error(&handle.invoke(42, SVec::new()));
        assert!(msg.contains("has no method 42"), "{msg}");
    }

    /// The host's side of a source call, recording what it was asked.
    #[derive(Default)]
    struct FakeHost {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeHost {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    #[async_trait::async_trait]
    impl SourceContext for FakeHost {
        fn root(&self) -> &Path {
            Path::new("/ws")
        }

        fn env_lookup(&self) -> Arc<dyn EnvLookup> {
            let calls = self.calls.clone();
            Arc::new(move |name: &str| {
                calls.lock().unwrap().push(format!("env {name}"));
                (name == "TOKEN_PREFIX").then(|| "pre-".to_owned())
            })
        }

        fn kinds(&self) -> &[MaterialKindDecl] {
            test_kinds()
        }

        async fn resolves(
            &self,
            program: &str,
            runner: Option<&str>,
        ) -> anyhow::Result<Option<String>> {
            self.record(format!("resolves {program} {runner:?}"));
            // Answered after a real suspension, as a runner lookup would be.
            tokio::task::yield_now().await;
            Ok((program == "missing").then(|| format!("`{program}` is not on PATH")))
        }

        async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
            self.record(format!("run {req:?}"));
            tokio::task::yield_now().await;
            match req.argv.first().map(String::as_str) {
                Some("fail") => anyhow::bail!("`fail` exited 1"),
                _ => Ok(CommandOutput {
                    stdout: b"t0k\xff".to_vec(),
                }),
            }
        }
    }

    /// The registered kinds the host hands a source, in these tests.
    fn test_kinds() -> &'static [MaterialKindDecl] {
        static KINDS: std::sync::LazyLock<Vec<MaterialKindDecl>> = std::sync::LazyLock::new(|| {
            vec![MaterialKindDecl::new("pair", &["left", "right"], &[])]
        });
        &KINDS
    }

    /// A source that asks the context for everything it offers.
    struct CmdSource;

    #[async_trait::async_trait]
    impl CredentialSource for CmdSource {
        fn name(&self) -> &str {
            "cmd"
        }

        async fn yields(
            &self,
            config: &serde_json::Value,
            kinds: &[MaterialKindDecl],
        ) -> anyhow::Result<Yield> {
            // Waits on this runtime's timer first.
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(
                config["panic"].as_bool() != Some(true),
                "blew up after waiting"
            );
            if let Some(name) = config["kind"].as_str() {
                let kind = kinds
                    .iter()
                    .find(|k| k.name == name)
                    .ok_or_else(|| anyhow::anyhow!("no kind {name}"))?;
                return Ok(Yield::Fields(kind.fields.iter().cloned().collect()));
            }
            match config["files"].as_bool() {
                Some(true) => Ok(Yield::Files(BTreeSet::from(["toolconfig".to_owned()]))),
                Some(false) => Ok(Yield::Fields(BTreeSet::from(["token".to_owned()]))),
                None => anyhow::bail!("`files` is required"),
            }
        }

        async fn probe(
            &self,
            ctx: &dyn SourceContext,
            config: &serde_json::Value,
        ) -> anyhow::Result<ProbeOutcome> {
            let program = config["program"].as_str().unwrap_or("helper");
            Ok(
                match ctx.resolves(program, config["runner"].as_str()).await? {
                    None => ProbeOutcome::Applies,
                    Some(reason) => ProbeOutcome::Skip {
                        reason,
                        sign_in_repairs: true,
                    },
                },
            )
        }

        async fn acquire(
            &self,
            ctx: &dyn SourceContext,
            config: &serde_json::Value,
        ) -> anyhow::Result<Acquired> {
            if config["panic"].as_bool() == Some(true) {
                panic!("source blew up");
            }
            if config["login"].as_bool() == Some(true) {
                return Ok(Acquired::NeedsLogin {
                    argv: vec![vec!["helper".to_owned(), "login".to_owned()]],
                    reason: None,
                });
            }
            let prefix = ctx.env("TOKEN_PREFIX").unwrap_or_default();
            let unset = ctx.env("UNSET");
            let out = ctx
                .run_command(CommandRequest {
                    argv: vec![
                        config["program"].as_str().unwrap_or("helper").to_owned(),
                        "get".to_owned(),
                    ],
                    env: vec![("HELPER_MODE".to_owned(), "json".to_owned())],
                    runner: config["runner"].as_str().map(str::to_owned),
                    timeout: Duration::from_millis(1500),
                })
                .await?;
            Ok(Acquired::Material(Material {
                fields: BTreeMap::from([
                    (
                        "token".to_owned(),
                        format!("{prefix}{}", String::from_utf8_lossy(&out.stdout)),
                    ),
                    ("root".to_owned(), ctx.root().display().to_string()),
                    ("unset".to_owned(), format!("{unset:?}")),
                    (
                        "kinds".to_owned(),
                        ctx.kinds()
                            .iter()
                            .map(|k| k.name.as_str())
                            .collect::<Vec<_>>()
                            .join(","),
                    ),
                ]),
                files: BTreeMap::new(),
                expires_at: Some(42),
                env_digest: None,
                expiry_note: None,
            }))
        }
    }

    fn json<T: Serialize>(v: &T) -> serde_json::Value {
        serde_json::to_value(v).expect("serializes")
    }

    #[test]
    fn every_source_method_round_trips_to_the_direct_answer() {
        let rt = rt();
        let host = PluginSource::new(
            "test",
            "cmd".to_owned(),
            make_dyn_source(Arc::new(CmdSource)),
        );
        assert_eq!(host.name(), "cmd");

        for config in [
            serde_json::json!({"files": true}),
            serde_json::json!({"files": false}),
            // A kind named in the config is looked up among the kinds handed
            // beside it.
            serde_json::json!({"kind": "pair"}),
        ] {
            assert_eq!(
                rt.block_on(host.yields(&config, test_kinds())).unwrap(),
                rt.block_on(CmdSource.yields(&config, test_kinds()))
                    .unwrap()
            );
        }
        assert_eq!(
            // From a thread with no runtime of its own.
            hcore::blocking::block_on(
                host.yields(&serde_json::json!({"kind": "pair"}), test_kinds())
            )
            .unwrap(),
            Yield::Fields(BTreeSet::from(["left".to_owned(), "right".to_owned()]))
        );

        let configs = [
            serde_json::json!({}),
            serde_json::json!({"program": "missing", "runner": "//tools:runner"}),
            serde_json::json!({"login": true}),
        ];
        for config in &configs {
            let (via_seam, direct) = (FakeHost::default(), FakeHost::default());
            let seam_probe = rt.block_on(host.probe(&via_seam, config)).unwrap();
            let direct_probe = rt.block_on(CmdSource.probe(&direct, config)).unwrap();
            assert_eq!(seam_probe, direct_probe, "probe {config}");

            let seam_acq = rt.block_on(host.acquire(&via_seam, config)).unwrap();
            let direct_acq = rt.block_on(CmdSource.acquire(&direct, config)).unwrap();
            assert_eq!(json(&seam_acq), json(&direct_acq), "acquire {config}");
            // The same context calls, in the same order, reached the host.
            assert_eq!(via_seam.calls(), direct.calls(), "calls {config}");
        }
        // The context answers did reach the source.
        let acquired = rt
            .block_on(host.acquire(&FakeHost::default(), &serde_json::json!({})))
            .unwrap();
        let Acquired::Material(m) = acquired else {
            panic!("expected material");
        };
        assert_eq!(m.fields["token"], "pre-t0k\u{fffd}");
        assert_eq!(m.fields["root"], "/ws");
        assert_eq!(m.fields["unset"], "None");
        assert_eq!(m.fields["kinds"], "pair");
    }

    #[test]
    fn a_source_error_and_a_host_error_cross_as_their_messages() {
        let rt = rt();
        let host = PluginSource::new(
            "test",
            "cmd".to_owned(),
            make_dyn_source(Arc::new(CmdSource)),
        );
        let err = rt
            .block_on(host.yields(&serde_json::json!({}), &[]))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("`files` is required"),
            "{err:#}"
        );
        // The host's `run_command` failed: the source's `?` hands it back.
        let err = rt
            .block_on(host.acquire(
                &FakeHost::default(),
                &serde_json::json!({"program": "fail"}),
            ))
            .unwrap_err();
        assert!(format!("{err:#}").contains("`fail` exited 1"), "{err:#}");
    }

    #[test]
    fn a_source_panic_is_the_calls_error() {
        let rt = rt();
        let host = PluginSource::new(
            "test",
            "cmd".to_owned(),
            make_dyn_source(Arc::new(CmdSource)),
        );
        // The synchronous call's too, at a later poll than its first.
        let err = rt
            .block_on(host.yields(&serde_json::json!({"panic": true}), &[]))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("blew up after waiting"),
            "{err:#}"
        );
        let err = rt
            .block_on(host.acquire(&FakeHost::default(), &serde_json::json!({"panic": true})))
            .unwrap_err();
        assert!(format!("{err:#}").contains("source blew up"), "{err:#}");
        // The source still answers afterwards.
        let probe = rt.block_on(host.probe(&FakeHost::default(), &serde_json::json!({})));
        assert_eq!(probe.unwrap(), ProbeOutcome::Applies);
    }

    /// A context that answers `root` and nothing else, for calling a
    /// source's handle directly.
    struct RootOnly;

    impl StableSourceContext for RootOnly {
        extern "C" fn call(&self, method: u32, _: SVec<u8>) -> SVec<u8> {
            match method {
                CONTEXT_ROOT => reply(Ok("/ws")),
                CONTEXT_KINDS => reply(Ok(Vec::<MaterialKindDecl>::new())),
                other => reply::<()>(Err(anyhow::anyhow!("no context call {other}"))),
            }
        }
        extern "C" fn invoke<'a>(&'a self, method: u32, _: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            dynify(stabby::boxed::Box::new(async move {
                reply::<()>(Err(anyhow::anyhow!("no context call {method}")))
            }))
        }
    }

    #[test]
    fn an_unknown_source_method_is_an_error_naming_it() {
        let handle = make_dyn_source(Arc::new(CmdSource));
        let msg = reply_error(&handle.call(42, encode(&serde_json::Value::Null)));
        assert!(msg.contains("no synchronous method 42"), "{msg}");
        let ctx: DynSourceContext = dynify(stabby::boxed::Box::new(RootOnly));
        let reply =
            futures::executor::block_on(handle.invoke(43, encode(&serde_json::Value::Null), ctx));
        let msg = reply_error(&reply);
        assert!(msg.contains("has no method 43"), "{msg}");
    }

    use hplugin::credential::source::{
        ChoiceFrom, ChoiceSlot, HostRefusal, SessionStatus, SignIn, SignInDecl, SignInReport,
        SignInStatus,
    };

    /// A source that signs in itself, using every login service the host
    /// offers.
    struct SigningSource;

    #[async_trait::async_trait]
    impl CredentialSource for SigningSource {
        fn name(&self) -> &str {
            "signing"
        }
        async fn yields(
            &self,
            _: &serde_json::Value,
            _: &[MaterialKindDecl],
        ) -> anyhow::Result<Yield> {
            Ok(Yield::Fields(BTreeSet::from(["token".to_owned()])))
        }
        async fn probe(
            &self,
            _: &dyn SourceContext,
            _: &serde_json::Value,
        ) -> anyhow::Result<ProbeOutcome> {
            Ok(ProbeOutcome::Applies)
        }
        async fn acquire(
            &self,
            ctx: &dyn SourceContext,
            _: &serde_json::Value,
        ) -> anyhow::Result<Acquired> {
            let role = ctx.choice("role", "1").await?;
            Ok(Acquired::NeedsLogin {
                argv: vec![],
                reason: Some(format!("role {role:?}")),
            })
        }
        fn sign_in(&self) -> Option<&dyn SignIn> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl SignIn for SigningSource {
        async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
            match config["state"].as_str() {
                Some(s) => Ok(SignInDecl {
                    state: vec![s.to_owned()],
                    pass_env: vec!["HTTPS_PROXY".to_owned()],
                    scopes: vec!["1".to_owned()],
                }),
                None => anyhow::bail!("`state` is required"),
            }
        }

        async fn login(
            &self,
            ctx: &dyn LoginContext,
            config: &serde_json::Value,
            req: LoginRequest,
        ) -> anyhow::Result<SignInReport> {
            if config["panic"].as_bool() == Some(true) {
                panic!("login blew up");
            }
            let dir = ctx.state_dir().map(|p| p.display().to_string());
            ctx.state_write("tmp/t.json", b"\x00\xffsecret").await?;
            let back = ctx.state_read("tmp/t.json").await?;
            ctx.state_remove("tmp").await?;
            let exit = ctx
                .run_interactive(CommandRequest {
                    argv: vec!["tool".into(), "login".into()],
                    env: vec![],
                    runner: None,
                    timeout: Duration::from_secs(1),
                })
                .await?;
            let options = config["options"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let chosen = match ctx
                .choose(ChoiceRequest {
                    id: "role".into(),
                    scope: "1".into(),
                    subject: "account 1".into(),
                    options,
                    hint: None,
                })
                .await
            {
                Ok(c) => c,
                // A source that swallows the refusal fails for another
                // reason: the host's refusal must still be what the call
                // ends with.
                Err(_) => anyhow::bail!("a later failure of the source's own"),
            };
            Ok(SignInReport {
                subject: format!(
                    "{dir:?} {} {exit:?} {}",
                    back.map(|b| b.len()).unwrap_or_default(),
                    req.rechoose
                ),
                selections: vec![("role".into(), chosen)],
                session_expires: None,
                refreshable: req.reauth,
                token_expires: None,
            })
        }

        async fn status(
            &self,
            ctx: &dyn SourceContext,
            config: &serde_json::Value,
        ) -> anyhow::Result<SignInStatus> {
            let token = ctx.state_read("home/token").await?;
            Ok(SignInStatus {
                subject: format!("account {}", config["state"]),
                choices: vec![ChoiceSlot {
                    id: "role".into(),
                    scope: "1".into(),
                    declared: config["role"].as_str().map(str::to_owned),
                }],
                session: SessionStatus {
                    subject: "the session".into(),
                    token_expires: token.map(|t| String::from_utf8_lossy(&t).into_owned()),
                    session_expires: None,
                    refreshable: true,
                },
            })
        }
    }

    /// `FakeHost`, signing in: state in memory, a fixed exit, and a choice
    /// that refuses when offered `refuse`.
    #[derive(Default)]
    struct FakeLogin {
        host: FakeHost,
        files: Mutex<BTreeMap<String, Vec<u8>>>,
    }

    #[async_trait::async_trait]
    impl SourceContext for FakeLogin {
        fn root(&self) -> &Path {
            self.host.root()
        }
        fn env_lookup(&self) -> Arc<dyn EnvLookup> {
            self.host.env_lookup()
        }
        fn kinds(&self) -> &[MaterialKindDecl] {
            self.host.kinds()
        }
        async fn resolves(&self, p: &str, r: Option<&str>) -> anyhow::Result<Option<String>> {
            self.host.resolves(p, r).await
        }
        async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
            self.host.run_command(req).await
        }
        fn state_dir(&self) -> Option<&Path> {
            Some(Path::new("/state/ab"))
        }
        async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.host.record(format!("read {rel}"));
            Ok(self.files.lock().unwrap().get(rel).cloned())
        }
        async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
            self.host.record(format!("write {rel}"));
            self.files
                .lock()
                .unwrap()
                .insert(rel.to_owned(), bytes.to_vec());
            Ok(())
        }
        async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
            self.host.record(format!("remove {rel}"));
            self.files
                .lock()
                .unwrap()
                .retain(|k, _| !k.starts_with(rel));
            Ok(())
        }
        async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
            self.host.record(format!("choice {id}/{scope}"));
            Ok(Some("Dev".into()))
        }
    }

    #[async_trait::async_trait]
    impl LoginContext for FakeLogin {
        async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
            self.host.record(format!("interactive {:?}", req.argv));
            Ok(CommandExit::Code(0))
        }
        async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
            self.host.record(format!("choose {:?}", req.options));
            if req.options.iter().any(|o| o == "refuse") {
                return Err(HostRefusal::Choice {
                    reason: "refused by the host".into(),
                }
                .into());
            }
            Ok(Chosen {
                value: req.options[0].clone(),
                from: ChoiceFrom::Only,
            })
        }
    }

    fn signing() -> PluginSource {
        PluginSource::new(
            "test",
            "signing".to_owned(),
            make_dyn_source(Arc::new(SigningSource)),
        )
    }

    #[test]
    fn abi_sign_in_login_round_trip() {
        let rt = rt();
        let host = signing();
        // `SOURCE_SIGN_IN` crosses: the decl, and a decl error as an error,
        // never as "no sign-in".
        let config = serde_json::json!({"state": "s1", "options": ["A"]});
        assert_eq!(
            rt.block_on(host.sign_in_decl(&config)).unwrap(),
            rt.block_on(SigningSource.sign_in_decl(&config)).unwrap()
        );
        let err = rt
            .block_on(host.sign_in_decl(&serde_json::json!({})))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("`state` is required"),
            "{err:#}"
        );
        // A source without a sign-in answers `None` across the seam.
        let plain = PluginSource::new("test", "cmd".into(), make_dyn_source(Arc::new(CmdSource)));
        assert_eq!(rt.block_on(plain.sign_in_decl(&config)).unwrap(), None);

        // `SOURCE_LOGIN` and every context id it uses cross, in order.
        let req = LoginRequest {
            reauth: true,
            rechoose: true,
        };
        let (via_seam, direct) = (FakeLogin::default(), FakeLogin::default());
        let sign_in = host.sign_in().expect("a plugin source can sign in");
        let seam = rt.block_on(sign_in.login(&via_seam, &config, req)).unwrap();
        let want = rt
            .block_on(SigningSource.login(&direct, &config, req))
            .unwrap();
        assert_eq!(seam, want);
        assert_eq!(via_seam.host.calls(), direct.host.calls());
        assert!(seam.subject.contains("/state/ab"), "{}", seam.subject);
        // `choice` crosses in acquire.
        let acquired = rt.block_on(host.acquire(&via_seam, &config)).unwrap();
        assert!(
            matches!(acquired, Acquired::NeedsLogin { reason: Some(ref r), .. } if r == "role Some(\"Dev\")"),
            "{acquired:?}"
        );
        // `SOURCE_SIGN_IN_STATUS` crosses, with the state read it makes.
        via_seam
            .files
            .lock()
            .unwrap()
            .insert("home/token".into(), b"2026-12-17T10:55:38Z".to_vec());
        let config = serde_json::json!({"state": "s1", "role": "Admin"});
        let seam = rt.block_on(sign_in.status(&via_seam, &config)).unwrap();
        let want = rt
            .block_on(SigningSource.status(&via_seam, &config))
            .unwrap();
        assert_eq!(seam, want);
        assert_eq!(
            seam.session.token_expires.as_deref(),
            Some("2026-12-17T10:55:38Z")
        );
        assert_eq!(seam.choices[0].declared.as_deref(), Some("Admin"));
    }

    #[test]
    fn host_refusal_ends_call_typed() {
        let rt = rt();
        let host = signing();
        let sign_in = host.sign_in().expect("sign-in");
        // The host refuses `choose`; the source swallows it and fails for its
        // own reason, but the call ends with the refusal, typed.
        let config = serde_json::json!({"state": "s", "options": ["refuse"]});
        let err = rt
            .block_on(sign_in.login(&FakeLogin::default(), &config, LoginRequest::default()))
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<HostRefusal>(),
                Some(HostRefusal::Choice { .. })
            ),
            "{err:#}"
        );
        assert!(!format!("{err:#}").contains("later failure"), "{err:#}");

        // A plugin error with no refusal keeps its text.
        let err = rt
            .block_on(host.sign_in_decl(&serde_json::json!({"x": 1})))
            .unwrap_err();
        assert!(err.downcast_ref::<HostRefusal>().is_none());

        // A panic inside `login` is the call's error.
        let err = rt
            .block_on(sign_in.login(
                &FakeLogin::default(),
                &serde_json::json!({"state": "s", "panic": true}),
                LoginRequest::default(),
            ))
            .unwrap_err();
        assert!(format!("{err:#}").contains("login blew up"), "{err:#}");
    }
}
