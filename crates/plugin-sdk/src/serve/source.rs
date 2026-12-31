//! Serves heph's calls to a credential source.

use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use crate::callback_error::callback_error;
use anyhow::Context as _;
use hplugin::credential::source::{
    ChoiceRequest, Chosen, CommandExit, CommandOutput, CommandRequest, CredentialSource, EnvLookup,
    LoginContext, MaterialKindDecl, SourceContext,
};
use plugin_abi::ability::With;
use plugin_abi::convert::credential::source as convert;
use plugin_abi::protocol::ops::source::{self, ability};
use plugin_abi::protocol::ops::source_cx;
use plugin_abi::protocol::pb;
use plugin_abi::session::{Cx, Refs};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) fn serve(
    source: Arc<dyn CredentialSource>,
    to: &mut Components<'_>,
) -> anyhow::Result<()> {
    let (name, of) = to.named("credential source", || Ok(source.name().to_owned()))?;
    // A source that panics here is declared with a sign-in. The caller that asks for the sign-in then
    // gets the panic as an error.
    let signs_in = of.says("sign_in", || source.sign_in().is_some());
    let signs_in = signs_in.unwrap_or(true);
    let root = to.workspace_root.to_owned();
    let source = Held::new(&of, "drop", source);
    let mut entry = source::Entry::new(name, Served { source, of, root });
    if !signs_in {
        entry = entry.without_sign_in();
    }
    to.add(
        pb::SourceDecl::default(),
        &source::ABILITIES,
        entry.serve(to.features()),
    )
}

struct Served {
    source: Held<Arc<dyn CredentialSource>>,
    of: Component,
    root: PathBuf,
}

impl Served {
    /// The context that the source may use during one call.
    fn heph(&self, context: convert::Context, mut refs: Refs) -> anyhow::Result<Heph> {
        let convert::Context {
            cx,
            state_dir,
            kinds,
        } = context;
        Ok(Heph {
            cx: Arc::new(source_cx::Handle::new(refs.take(Some(cx))?)),
            root: self.root.clone(),
            state_dir,
            kinds,
            plugin: self.of.plugin.clone(),
        })
    }
}

impl source::Source for Served {
    type Abilities = With<ability::SignIn>;

    async fn yields(&self, request: pb::YieldsRequest, _: Cx) -> anyhow::Result<pb::YieldsReply> {
        let (config, kinds) = convert::yields_request_from_pb(request)?;
        let source = self.source.clone();
        let body = async move {
            Ok(convert::yields_reply_to_pb(
                source.yields(&config, &kinds).await?,
            ))
        };
        runtime::spawn(&self.of, "yields", "", body).await
    }

    async fn probe(
        &self,
        request: pb::SourceProbeRequest,
        refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::SourceProbeReply> {
        let (context, config) = convert::probe_request_from_pb(request)?;
        let (source, heph) = (self.source.clone(), self.heph(context, refs)?);
        let body = async move {
            Ok(convert::probe_reply_to_pb(
                source.probe(&heph, &config).await?,
            ))
        };
        runtime::spawn(&self.of, "probe", "", body).await
    }

    async fn acquire(
        &self,
        request: pb::AcquireRequest,
        refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::AcquireReply> {
        let (context, config) = convert::acquire_request_from_pb(request)?;
        let (source, heph) = (self.source.clone(), self.heph(context, refs)?);
        let body =
            async move { convert::acquire_reply_to_pb(source.acquire(&heph, &config).await?) };
        runtime::spawn(&self.of, "acquire", "", body).await
    }
}

/// The error for a source that declared a sign-in and then returns none. The source declares this only
/// once, but is asked for its [`SignIn`] again at each call.
///
/// [`SignIn`]: hplugin::credential::source::SignIn
const NO_SIGN_IN: &str = "the source has no sign-in any more";

impl source::SignIn for Served {
    async fn describe_sign_in(
        &self,
        request: pb::DescribeSignInRequest,
        _: Cx,
    ) -> anyhow::Result<pb::DescribeSignInReply> {
        let config = convert::describe_sign_in_request_from_pb(request)?;
        let source = self.source.clone();
        let body = async move {
            Ok(convert::describe_sign_in_reply_to_pb(
                source.sign_in_decl(&config).await?,
            ))
        };
        runtime::spawn(&self.of, "sign_in", "", body).await
    }

    async fn login(
        &self,
        request: pb::LoginRequest,
        refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::LoginReply> {
        let (context, config, wanted) = convert::login_request_from_pb(request)?;
        let (source, heph) = (self.source.clone(), self.heph(context, refs)?);
        let body = async move {
            let sign_in = source.sign_in().context(NO_SIGN_IN)?;
            let report = sign_in.login(&heph, &config, wanted).await?;
            Ok(convert::login_reply_to_pb(report))
        };
        runtime::spawn(&self.of, "login", "", body).await
    }

    async fn sign_in_status(
        &self,
        request: pb::SignInStatusRequest,
        refs: Refs,
        _: Cx,
    ) -> anyhow::Result<pb::SignInStatusReply> {
        let (context, config) = convert::status_request_from_pb(request)?;
        let (source, heph) = (self.source.clone(), self.heph(context, refs)?);
        let body = async move {
            let sign_in = source.sign_in().context(NO_SIGN_IN)?;
            let status = sign_in.status(&heph, &config).await?;
            Ok(convert::status_reply_to_pb(status))
        };
        runtime::spawn(&self.of, "sign_in_status", "", body).await
    }
}

/// Lets a source ask heph for things during one call.
struct Heph {
    cx: Arc<source_cx::Handle>,
    root: PathBuf,
    state_dir: Option<PathBuf>,
    kinds: Vec<MaterialKindDecl>,
    plugin: Arc<str>,
}

impl Heph {
    fn answered<T>(&self, asked: &str, answer: anyhow::Result<T>) -> anyhow::Result<T> {
        answer.map_err(|why| callback_error(asked, Some(&self.plugin), why))
    }
}

#[async_trait::async_trait]
impl SourceContext for Heph {
    fn root(&self) -> &Path {
        &self.root
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        let cx = self.cx.clone();
        // A variable that heph cannot answer for looks unset, because a lookup cannot return an error.
        Arc::new(move |name: &str| {
            let reply = cx.env(convert::env_request_to_pb(name));
            reply.ok().and_then(convert::env_reply_from_pb)
        })
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        &self.kinds
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let request = convert::resolves_request_to_pb(program, runner);
        let reply = self.cx.resolves(request).await;
        self.answered("resolves", reply.map(convert::resolves_reply_from_pb))
    }

    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        let request = convert::run_command_request_to_pb(req);
        let reply = self.cx.run_command(request).await;
        self.answered(
            "run_command",
            reply.and_then(convert::run_command_reply_from_pb),
        )
    }

    fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let request = convert::state_read_request_to_pb(rel);
        let reply = self.cx.state_read(request).await;
        self.answered("state_read", reply.map(convert::state_read_reply_from_pb))
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let request = convert::state_write_request_to_pb(rel, bytes);
        let reply = self.cx.state_write(request).await;
        self.answered("state_write", reply.map(drop))
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        let request = convert::state_remove_request_to_pb(rel);
        let reply = self.cx.state_remove(request).await;
        self.answered("state_remove", reply.map(drop))
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        let request = convert::choice_request_to_pb(id, scope);
        let reply = self.cx.choice(request).await;
        self.answered("choice", reply.map(convert::choice_reply_from_pb))
    }
}

/// Only a login gets this context. Outside a login, heph refuses both calls.
#[async_trait::async_trait]
impl LoginContext for Heph {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        let timeout = req.timeout;
        let request = convert::run_interactive_request_to_pb(req);
        let reply = self.cx.run_interactive(request).await;
        let end = reply.and_then(|r| convert::run_interactive_reply_from_pb(r, timeout));
        self.answered("run_interactive", end)
    }

    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        let request = convert::choose_request_to_pb(req);
        let reply = self.cx.choose(request).await;
        self.answered("choose", reply.and_then(convert::choose_reply_from_pb))
    }
}
