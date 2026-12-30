//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::pluginoci::credential::{Docker, presenters};
use hplugin::credential::kit::testing::{helper_config_sample, material, present_req};
use hplugin::credential::{CheckRequest, CredentialPresenter, RespondRequest};
use plugin_testkit::{Loaded, Plugin, loaded};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// `plugin` as heph has it, in the runtime that the test runs in.
pub(crate) fn linked(plugin: Plugin) -> Loaded {
    // Of heph's home the plugin only gets a directory that it doesn't use.
    let home = tempfile::tempdir().expect("tempdir");
    loaded("oci", Path::new("/ws"), home.path(), |_| Ok(plugin)).expect("load")
}

fn presenter() -> Arc<dyn CredentialPresenter> {
    let plugin = presenters()
        .into_iter()
        .fold(Plugin::new(), Plugin::presenter);
    linked(plugin).presenters.remove(0)
}

fn check(config: serde_json::Value) -> CheckRequest {
    CheckRequest {
        credential: "//auth:c".to_owned(),
        config,
        env: BTreeMap::new(),
        files: BTreeMap::new(),
    }
}

fn asked(config: serde_json::Value, fields: &[(&str, &str)], stdin: &str) -> RespondRequest {
    RespondRequest {
        operation: Some("get".to_owned()),
        stdin: stdin.to_owned(),
        material: material(fields, None),
        config: Some(config),
    }
}

/// The SDK refuses a setting that the presenter reads and does not declare, so
/// each that it reads has to be declared. Each answer is the one that it gives
/// in the plugin itself.
#[tokio::test(flavor = "multi_thread")]
async fn every_setting_of_the_presenter_passes() {
    let there = presenter();
    let decl = there.declaration();
    assert_eq!(decl, Docker.declaration());
    let names: Vec<_> = decl.helper_fields.iter().map(|f| &*f.name).collect();
    assert_eq!(names, ["registries", "username"]);

    let config = helper_config_sample(&decl.helper_fields);
    let request = check(config.clone());
    let claims = there.check(&request).await.expect("check");
    assert_eq!(claims, Docker.check(&request).await.expect("check"));
    let requires = there.requires(&config).await.expect("requires");
    let here = Docker.requires(&config).await.expect("requires");
    assert_eq!(requires, here);
    let token = [("token", "t")];
    let request = present_req("//auth:c", config.clone(), &material(&token, None));
    let rendered = there.present(&request).await.expect("present");
    assert_eq!(rendered, Docker.present(&request).await.expect("present"));
    let request = asked(config, &token, "x\n");
    let answer = there.respond(&request).await.expect("respond");
    assert_eq!(answer, Docker.respond(&request).await.expect("respond"));
}

/// Neither the text of an error nor its `Debug` holds what the credential does.
#[tokio::test(flavor = "multi_thread")]
async fn no_error_quotes_a_secret() {
    let there = presenter();
    let hold = [("token", "SECRET-token"), ("refresh", "SECRET-refresh")];
    let named = [("username", "SECRET-user")];
    let ghcr = json!({"registries": ["ghcr.io"]});
    let wrong = json!({"registries": "ghcr.io"});

    let mut errors = Vec::new();
    for (config, fields, stdin, says) in [
        (&ghcr, &hold[..], "quay.io", "none of the declared ghcr.io"),
        (&ghcr, &hold[..], "ghcr.io", "has a token but no username"),
        (&ghcr, &named[..], "ghcr.io", "token"),
        (&wrong, &hold[..], "ghcr.io", "expected a sequence"),
    ] {
        let request = asked(config.clone(), fields, stdin);
        let why = there.respond(&request).await.expect_err("refused");
        errors.push((why, says));
    }
    let request = present_req("//auth:c", wrong, &material(&hold, None));
    let why = there.present(&request).await.expect_err("refused");
    errors.push((why, "expected a sequence"));

    for (why, says) in errors {
        let why = format!("{why:#} {why:?}");
        assert!(why.contains(says), "{why}");
        assert!(!why.contains("SECRET"), "{why}");
    }
}
