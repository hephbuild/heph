//! A plugin's credential presenter, as heph's own [`CredentialPresenter`].

use crate::call::Caller;
use crate::load::Created;
use anyhow::Context as _;
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, Claim, CredentialPresenter, MergeRequest, Merged,
    PluginCredentialDecl, PresentRequest, PresenterDecl, Rendered, RespondRequest, ServeRequest,
    ServeResponse,
};
use hplugin::diagnostic::Stage;
use plugin_abi::convert::credential::{
    credential_decl_from_pb, present as convert, presenter_decl_from_pb,
};
use plugin_abi::feature::Absent;
use plugin_abi::protocol::ops::presenter;
use plugin_abi::protocol::pb;
use std::sync::Arc;

pub(crate) fn remote(
    created: Created,
    mut decl: pb::PresenterDecl,
) -> anyhow::Result<Arc<dyn CredentialPresenter>> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let handle = presenter::Handle::new(remote);
    // A presenter without the ability is treated as one that does not declare it, so heph never asks
    // it for that.
    if !handle.has_helper() {
        decl.helper = None.into();
    }
    if !handle.has_listener() {
        decl.listener = None.into();
    }
    // The merge keeps its declaration. A user who presents config keys needs a merge, and its error then
    // says who has to upgrade. Without the declaration, heph would refuse the keys as keys that the
    // presenter does not declare.
    let decl = presenter_decl_from_pb(decl);
    let decl = decl.with_context(|| format!("the credential presenter `{name}`"))?;
    Ok(Arc::new(RemotePresenter {
        name,
        decl,
        handle,
        caller,
    }))
}

/// What the plugin declares about credentials, apart from its components.
pub(crate) fn declared(decl: pb::CredentialDecl) -> anyhow::Result<PluginCredentialDecl> {
    credential_decl_from_pb(decl).context("what it says about credentials")
}

/// The error for a call to an ability that the declaration leaves out. heph itself reads the
/// declaration first and makes no such call.
fn unasked(ability: Absent) -> anyhow::Error {
    anyhow::Error::msg(ability)
}

/// A presenter in a plugin. Only dropping a call can stop it.
struct RemotePresenter {
    name: String,
    decl: PresenterDecl,
    // Before `caller`, whose drop can close the connection.
    handle: presenter::Handle,
    caller: Caller,
}

impl RemotePresenter {
    /// The result of a call at `stage`, including a call that heph could not make.
    fn done<T>(&self, stage: Stage, answer: anyhow::Result<T>) -> anyhow::Result<T> {
        answer.map_err(|why| self.caller.failed_by_itself(why, stage))
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for RemotePresenter {
    fn name(&self) -> &str {
        &self.name
    }

    fn declaration(&self) -> PresenterDecl {
        self.decl.clone()
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let asked = async {
            let present = convert::Present::of(req.clone(), &self.decl)?;
            let shims = present.credential_shims.clone();
            let request = convert::present_request_to_pb(present)?;
            let reply = self.handle.present(request).await?;
            convert::present_reply_from_pb(reply, &shims)
        };
        self.done(Stage::Run, asked.await)
    }

    async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let asked = async {
            let request = convert::accepts_request_to_pb(config)?;
            convert::accepts_reply_from_pb(self.handle.accepts(request).await?)
        };
        self.done(Stage::Parse, asked.await)
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let asked = async {
            let request = convert::check_request_to_pb(req)?;
            convert::check_reply_from_pb(self.handle.check(request).await?)
        };
        self.done(Stage::Parse, asked.await)
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        if req.parts.is_empty() {
            return Ok(Merged::default());
        }
        let asked = async {
            let request = convert::merge_request_to_pb(req.clone())?;
            let reply = self.handle.merge(request).map_err(unasked)?.await?;
            Ok(convert::merge_reply_from_pb(reply))
        };
        self.done(Stage::Run, asked.await)
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let asked = async {
            // Without the ability nothing is sent. The request is not converted, so that the error is
            // about the missing ability and not about the request.
            let request = match self.handle.has_helper() {
                true => convert::respond_request_to_pb(req.clone(), &self.decl)?,
                false => Default::default(),
            };
            let reply = self.handle.respond(request).map_err(unasked)?.await?;
            convert::respond_reply_from_pb(reply)
        };
        self.done(Stage::Run, asked.await)
    }

    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        let asked = async {
            let request = match self.handle.has_listener() {
                true => convert::admit_request_to_pb(req.clone(), &self.decl)?,
                false => Default::default(),
            };
            let reply = self.handle.admit(request).map_err(unasked)?.await?;
            convert::admit_reply_from_pb(reply)
        };
        self.done(Stage::Run, asked.await)
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        let asked = async {
            let request = match self.handle.has_listener() {
                true => convert::serve_request_to_pb(req.clone(), &self.decl)?,
                false => Default::default(),
            };
            let reply = self.handle.serve(request).map_err(unasked)?.await?;
            convert::serve_reply_from_pb(reply)
        };
        self.done(Stage::Run, asked.await)
    }
}
