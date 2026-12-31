//! Serves heph's calls to a credential presenter.

use super::components::Components;
use super::drops::Held;
use super::runtime::{self, Component};
use anyhow::Context as _;
use hplugin::credential::{
    CredentialPresenter, HelperField, PluginCredentialDecl, check_helper_config,
};
use plugin_abi::ability::With;
use plugin_abi::convert::credential::{
    credential_decl_to_pb, present as convert, presenter_decl_to_pb,
};
use plugin_abi::convert::value::{Templates, value_of_json};
use plugin_abi::protocol::ops::presenter::{self, ability};
use plugin_abi::protocol::pb;
use plugin_abi::session::Cx;
use std::sync::Arc;

/// Adds a presenter. It gets only the abilities whose details are in its declaration.
pub(super) fn serve(
    presenter: Arc<dyn CredentialPresenter>,
    to: &mut Components<'_>,
) -> anyhow::Result<()> {
    let (name, of) = to.named("credential presenter", || Ok(presenter.name().to_owned()))?;
    let decl = of.declares(|| presenter.declaration())?;
    let settings = decl.helper_fields.clone();
    let decl = presenter_decl_to_pb(decl);
    let decl = decl.with_context(|| format!("the credential presenter `{name}`"))?;
    let served = Served {
        presenter: Held::new(&of, "drop", presenter),
        of,
        name: name.clone(),
        settings,
    };
    let mut entry = presenter::Entry::new(name, served);
    if decl.helper.is_unset() {
        entry = entry.without_helper();
    }
    if decl.listener.is_unset() {
        entry = entry.without_listener();
    }
    if decl.merge.is_unset() {
        entry = entry.without_merge();
    }
    to.add(decl, &presenter::ABILITIES, entry.serve(to.features()))
}

/// What the plugin declares about credentials, apart from its components. `None` if it declares
/// nothing.
pub(super) fn declared(decl: &PluginCredentialDecl) -> anyhow::Result<Option<pb::CredentialDecl>> {
    let says = *decl != PluginCredentialDecl::default();
    Ok(says.then(|| credential_decl_to_pb(decl.clone())))
}

struct Served {
    presenter: Held<Arc<dyn CredentialPresenter>>,
    of: Component,
    name: String,
    /// The settings that the presenter declares.
    settings: Vec<HelperField>,
}

impl Served {
    /// Checks `config` against the declared settings. heph does this check only for a presenter config
    /// that a function declares, so the SDK does it here and the author does not have to.
    fn holds_to_settings(&self, config: &serde_json::Value) -> anyhow::Result<()> {
        let config = value_of_json(config, Templates::Allowed)?;
        check_helper_config(&self.name, &self.settings, &config)
    }
}

impl presenter::Presenter for Served {
    type Abilities = With<ability::Helper, With<ability::Listener, With<ability::Merge>>>;

    async fn present(
        &self,
        request: pb::PresentRequest,
        _: Cx,
    ) -> anyhow::Result<pb::PresentReply> {
        let request = convert::present_request_from_pb(request)?.into_request()?;
        let (presenter, key) = (self.presenter.clone(), request.credential.clone());
        let body = async move {
            let rendered = presenter.present(&request).await?;
            convert::present_reply_to_pb(rendered, &request.credential_shims)
        };
        runtime::spawn(&self.of, "present", key, body).await
    }

    async fn accepts(
        &self,
        request: pb::AcceptsRequest,
        _: Cx,
    ) -> anyhow::Result<pb::AcceptsReply> {
        let config = convert::accepts_request_from_pb(request)?;
        // Check the settings here too, because heph may call this before `check`.
        self.holds_to_settings(&config)?;
        let presenter = self.presenter.clone();
        let body = async move { convert::accepts_reply_to_pb(presenter.requires(&config).await?) };
        runtime::spawn(&self.of, "requires", "", body).await
    }

    async fn check(&self, request: pb::CheckRequest, _: Cx) -> anyhow::Result<pb::CheckReply> {
        let request = convert::check_request_from_pb(request)?;
        self.holds_to_settings(&request.config)?;
        let (presenter, key) = (self.presenter.clone(), request.credential.clone());
        let body = async move { Ok(convert::check_reply_to_pb(presenter.check(&request).await?)) };
        runtime::spawn(&self.of, "check", key, body).await
    }
}

impl presenter::Merge for Served {
    async fn merge(&self, request: pb::MergeRequest, _: Cx) -> anyhow::Result<pb::MergeReply> {
        let request = convert::merge_request_from_pb(request)?;
        let presenter = self.presenter.clone();
        let body = async move { Ok(convert::merge_reply_to_pb(presenter.merge(&request).await?)) };
        runtime::spawn(&self.of, "merge", "", body).await
    }
}

impl presenter::Helper for Served {
    async fn respond(
        &self,
        request: pb::RespondRequest,
        _: Cx,
    ) -> anyhow::Result<pb::RespondReply> {
        let request = convert::respond_request_from_pb(request)?;
        let presenter = self.presenter.clone();
        let body = async move {
            Ok(convert::respond_reply_to_pb(
                presenter.respond(&request).await?,
            ))
        };
        runtime::spawn(&self.of, "respond", "", body).await
    }
}

impl presenter::Listener for Served {
    async fn admit(&self, request: pb::AdmitRequest, _: Cx) -> anyhow::Result<pb::AdmitReply> {
        let request = convert::admit_request_from_pb(request)?;
        let presenter = self.presenter.clone();
        let body = async move { Ok(convert::admit_reply_to_pb(presenter.admit(&request).await?)) };
        runtime::spawn(&self.of, "admit", "", body).await
    }

    async fn serve(&self, request: pb::ServeRequest, _: Cx) -> anyhow::Result<pb::ServeReply> {
        let request = convert::serve_request_from_pb(request)?;
        let presenter = self.presenter.clone();
        let body = async move { Ok(convert::serve_reply_to_pb(presenter.serve(&request).await?)) };
        runtime::spawn(&self.of, "serve", "", body).await
    }
}
