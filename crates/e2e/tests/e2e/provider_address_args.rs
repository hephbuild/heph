#![expect(
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Each builtin provider's address args ([`Provider::address_args`]) through
//! the real engine. An address with one of them resolves. An address with any
//! other arg is refused at `get`, with a typed error that names the args the
//! target takes. `plugingo-e2e` covers the args of plugin-go.
//!
//! [`Provider::address_args`]: hplugin::provider::Provider::address_args

use crate::common::Workspace;
use hcore::hmemoizer::downcast_chain_ref;
use heph::engine::{Engine, ParamError};
use heph::htaddr::Addr;
use heph::pluginquery;
use hplugin_oci::pluginoci;
use std::collections::BTreeMap;
use std::sync::Arc;

/// `addr` with `extra` added to its args.
fn with_extra(addr: &Addr, extra: &str) -> Addr {
    let mut args: BTreeMap<String, String> = addr.args.clone();
    args.insert(extra.to_owned(), "1".to_owned());
    Addr::new(addr.package.clone(), addr.name.clone(), args)
}

/// `accepted` resolves; the same address with an undeclared `zz` is refused,
/// naming the provider's args `want`.
async fn check(e: &Arc<Engine>, accepted: &Addr, want: &[&str]) {
    Arc::clone(e)
        .get_spec(e.new_state(), accepted)
        .await
        .unwrap_or_else(|err| panic!("{accepted}: {err:#}"));

    let refused = with_extra(accepted, "zz");
    let err = Arc::clone(e)
        .get_spec(e.new_state(), &refused)
        .await
        .err()
        .unwrap_or_else(|| panic!("{refused}: an undeclared arg resolved"));
    match downcast_chain_ref::<ParamError>(&err) {
        Some(ParamError::UndeclaredArg {
            arg,
            declared,
            provider_args,
            ..
        }) => {
            assert_eq!(arg, "zz", "{refused}");
            assert!(declared.is_empty(), "{refused}: {declared:?}");
            assert_eq!(provider_args, want, "{refused}");
        }
        other => panic!("{refused}: {other:?}: {err:#}"),
    }
}

#[tokio::test]
async fn fs_address_args() {
    let ws = Workspace::new();
    ws.write_file("p/a.txt", "a");
    let want = ["e", "f", "p"];
    check(
        &ws.engine,
        &hbuiltins::pluginfs::file_addr("p/a.txt"),
        &want,
    )
    .await;
    check(
        &ws.engine,
        &hbuiltins::pluginfs::glob_addr("p/*.txt", &["p/b.txt"]),
        &want,
    )
    .await;
}

#[tokio::test]
async fn query_address_args() {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "echo a > $OUT", out = "o.txt")"#,
    );
    let addr = pluginquery::query_addr("//p/...", "p", &[pluginquery::NO_PROVIDER_EXCLUSION]);
    check(
        &ws.engine,
        &addr,
        &["_base", "_origin", "exclude_provider", "expr"],
    )
    .await;
}

#[tokio::test]
async fn oci_address_args() {
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace tempdir")
        .with_plugin("oci", |init| {
            Ok(heph::engine::PluginParts::default()
                .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name))))
        })
        .build()
        .expect("build workspace");
    let addr = Addr::new(
        pluginoci::platform::PKG.into(),
        pluginoci::platform::TARGET.to_owned(),
        BTreeMap::from([(pluginoci::platform::BUILDER_ARG.to_owned(), "b".to_owned())]),
    );
    check(&ws.engine, &addr, &[pluginoci::platform::BUILDER_ARG]).await;
}
