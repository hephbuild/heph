//! How a driver asks one of the run's credentials to answer a request
//! (`AskCredential*` in `attached.proto`).

use crate::convert::not_empty;
use crate::protocol::pb;
use anyhow::Context as _;
use hplugin::credential::check_helper_operation;

/// One question. It has no `Debug`, because `input` may hold a secret.
pub struct AskCredential {
    /// [`Presented::helper`](super::Presented::helper) of the credential.
    pub helper: String,
    pub operation: Option<String>,
    pub input: Vec<u8>,
}

pub fn ask_credential_to_pb(ask: AskCredential) -> pb::AskCredentialRequest {
    let AskCredential {
        helper,
        operation,
        input,
    } = ask;
    pb::AskCredentialRequest {
        helper: Some(helper),
        operation,
        input: Some(input),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn ask_credential_from_pb(ask: pb::AskCredentialRequest) -> anyhow::Result<AskCredential> {
    let pb::AskCredentialRequest {
        helper,
        operation,
        input,
        __buffa_unknown_fields: _,
    } = ask;
    check_helper_operation(operation.as_deref()).context("AskCredentialRequest.operation")?;
    Ok(AskCredential {
        helper: not_empty(helper, "AskCredentialRequest.helper")?,
        operation,
        input: input.unwrap_or_default(),
    })
}

pub fn ask_credential_reply_to_pb(output: Vec<u8>) -> pb::AskCredentialReply {
    pb::AskCredentialReply {
        output: Some(output),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn ask_credential_reply_from_pb(reply: pb::AskCredentialReply) -> Vec<u8> {
    let pb::AskCredentialReply {
        output,
        __buffa_unknown_fields: _,
    } = reply;
    output.unwrap_or_default()
}
