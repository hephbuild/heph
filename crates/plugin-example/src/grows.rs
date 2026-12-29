//! What an author does with heph's types beyond [`Greet`](super::Greet): builds
//! them, takes them apart, and matches them. It stands for every plugin that is
//! already written, so if a change in heph means editing this file, it is that
//! change that is wrong: a new field or variant must not break it.

use plugin_sdk::credential::source::{Acquired, ProbeOutcome};
use plugin_sdk::driver::targetdef::path::{CodegenMode, Content, Path};
use plugin_sdk::driver::targetdef::{Output, TargetDef};
use plugin_sdk::driver::{ParseRequest, ParseResponse};
use plugin_sdk::exec_runner::{ClientEndpoint, ClientRoute, HostRoute, RunnerCtx};
use plugin_sdk::provider::{MetaError, TargetSpec};
use plugin_sdk::value::ParamType;
use plugin_sdk::{anyhow, async_trait};

/// A def that is made in one go, from a request that is taken apart.
pub fn formats(request: ParseRequest) -> anyhow::Result<ParseResponse> {
    let ParseRequest { target_spec, .. } = request;
    let TargetSpec { addr, labels, .. } = &*target_spec;
    let file = Content::FilePath(format!("{}/greeting", addr.package));
    let file = Path::new(file)
        .with_codegen_tree(CodegenMode::in_place(true))
        .with_collect(true);
    let def = TargetDef::new(addr.clone())
        .with_labels(labels.clone())
        .with_outputs(vec![Output::new("", vec![file])])
        .with_hash("formats 1");
    Ok(ParseResponse::new(def))
}

pub fn writes_back(mode: &CodegenMode) -> &'static str {
    match mode {
        CodegenMode::None => "never",
        CodegenMode::InPlace {
            write_on_failure: true,
            ..
        } => "always",
        CodegenMode::InPlace { .. } => "after a success",
        _ => "somehow",
    }
}

pub fn says(ty: &ParamType) -> String {
    match ty {
        ParamType::String => "text".to_owned(),
        ParamType::List(item) => format!("a list of {}", says(item)),
        ParamType::Named { name, .. } => name.clone(),
        _ => "something else".to_owned(),
    }
}

pub fn wrong_param(why: &MetaError) -> Option<&str> {
    match why {
        MetaError::ParamDefault { name, .. } | MetaError::DuplicateParam(name) => Some(name),
        _ => None,
    }
}

/// A runner whose targets have no way to a socket of the host's.
pub struct Afar;

#[async_trait]
impl HostRoute for Afar {
    async fn route_to_client(&self, _: &RunnerCtx<'_>, endpoint: &ClientEndpoint) -> ClientRoute {
        match endpoint {
            ClientEndpoint::Loopback(_) => ClientRoute::Direct,
            ClientEndpoint::HelperSocket { path, .. } => {
                ClientRoute::unreachable(format!("{} is on the host", path.display()))
            }
            _ => ClientRoute::unreachable("a way in that this runner doesn't know"),
        }
    }
}

/// The source of a credential that nobody has signed in to.
pub fn signed_out() -> (ProbeOutcome, Acquired) {
    let login = vec![vec!["cloud".to_owned(), "login".to_owned()]];
    (
        ProbeOutcome::skip_until_sign_in("signed out"),
        Acquired::needs_login(login, None),
    )
}
