//! The presentation of an access token for a download from a store that takes
//! it as a bearer token. A function that declares it returns what
//! `heph.http_fetch.bearer` returns for the store's host.

use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::credential::declare::presentation_ty_with;
use hplugin::credential::kit::helper_fields;
use hplugin::credential::{HelperFieldType, helper_dict_ty};
use std::collections::HashMap;

/// The presenter that sends a bearer token. It is part of heph's builtin
/// `http_fetch` plugin, which a vendor's plugin cannot link.
const PRESENTER: &str = "http_fetch.bearer";

/// The type of what [`bearer_for`] returns.
pub fn bearer_ty() -> ParamType {
    presentation_ty_with(helper_dict_ty(
        PRESENTER,
        &helper_fields(&[("hosts", HelperFieldType::Strings)]),
    ))
}

/// The presentation that sends the credential's token to `host` and to no other
/// server. `host` has a port if the port is not the default one.
pub fn bearer_for(host: String) -> Value {
    let helper = HashMap::from([
        (
            "presenter".to_string(),
            Value::String(PRESENTER.to_string()),
        ),
        ("hosts".to_string(), Value::List(vec![Value::String(host)])),
    ]);
    Value::Map(HashMap::from([("helper".to_string(), Value::Map(helper))]))
}
