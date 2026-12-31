#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use hplugin::credential::declare::testing::{
    assert_pure_across_environments, call, call_with, canonical,
};
use serde_json::json;

/// A function, its arguments, and what its refusal must say.
type Refusal<'a> = (&'a [(&'a str, Value)], &'a str);

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn def(name: &str) -> PluginFnDef {
    functions("azure")
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no function heph.azure.{name}"))
}

fn expand(name: &str, named: &[(&str, Value)]) -> anyhow::Result<serde_json::Value> {
    call(&def(name), named).map(|v| canonical(&v))
}

/// The presentation is the token in a file named by
/// `AZURE_FEDERATED_TOKEN_FILE`, and the identity it is federated to.
#[test]
fn workload_presents_the_token_file_and_the_ids() -> anyhow::Result<()> {
    let got = expand(
        "workload",
        &[
            ("client_id", s("client-123")),
            ("tenant_id", s("tenant-456")),
        ],
    )?;
    assert_eq!(
        got,
        json!({
            "files": {"token": "${id_token}"},
            "env": {
                "AZURE_FEDERATED_TOKEN_FILE": "${file:token}",
                "AZURE_CLIENT_ID": "client-123",
                "AZURE_TENANT_ID": "tenant-456",
            },
        })
    );
    Ok(())
}

/// A bad argument fails at BUILD evaluation, naming the function and the
/// argument.
#[test]
fn bad_arguments_are_refused_naming_the_function() {
    let cases: &[Refusal<'_>] = &[
        (&[("tenant_id", s("t"))], "client_id"),
        (&[("client_id", s("c"))], "tenant_id"),
        (
            &[("client_id", s("")), ("tenant_id", s("t"))],
            "heph.azure.workload: `client_id` must not be empty",
        ),
        (
            &[("client_id", s("c")), ("tenant_id", s(""))],
            "heph.azure.workload: `tenant_id` must not be empty",
        ),
        (
            &[("client_id", Value::Int(1)), ("tenant_id", s("t"))],
            "client_id",
        ),
        (
            &[
                ("client_id", s("c")),
                ("tenant_id", s("t")),
                ("audience", s("x")),
            ],
            "audience",
        ),
    ];
    for (args, want) in cases {
        let err = expand("workload", args).expect_err(want);
        assert!(format!("{err:#}").contains(want), "{args:?}: {err:#}");
    }
}

#[test]
fn every_function_is_documented() {
    for d in functions("azure") {
        assert!(!d.doc.is_empty(), "heph.azure.{} has no doc", d.name);
    }
}

/// Same arguments, same declaration, with the environment (`AZURE_*`
/// included), `$HOME` and the cwd changed between the calls.
#[test]
fn convenience_functions_are_pure() {
    // The variables `workload` presents: a function that read them instead
    // of its arguments would render these.
    const BAIT: &[(&str, &str)] = &[
        (CLIENT_ID_ENV, "heph-purity-client"),
        (TENANT_ID_ENV, "heph-purity-tenant"),
        (TOKEN_FILE_ENV, "/nonexistent/heph-purity-azure-token"),
    ];
    assert_pure_across_environments(
        "functions::tests::convenience_functions_are_pure",
        BAIT,
        || {
            let w = expand("workload", &[("client_id", s("c")), ("tenant_id", s("t"))])
                .unwrap_or_else(|e| panic!("workload: {e:#}"));
            let b = call_with(&def("blob_auth"), vec![s("acmetools")], &[])
                .map(|v| canonical(&v))
                .unwrap_or_else(|e| panic!("blob_auth: {e:#}"));
            let every: Vec<String> = functions("azure").into_iter().map(|d| d.name).collect();
            assert_eq!(
                every,
                [
                    "workload",
                    "blob_auth",
                    // What it declares: `blob_is_pure`.
                    "blob",
                ],
                "every function is rendered"
            );
            json!({ "workload": w, "blob_auth": b })
        },
    );
}
