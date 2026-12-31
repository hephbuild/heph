//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::s3::S3Auth;
use crate::sso_account::SsoAccountSource;
use crate::{Aws, PLUGIN};
use hcore::htvalue::Value;
use hplugin::credential::kit::HttpHelperRequest;
use hplugin::credential::kit::testing::material;
use hplugin::credential::source::CredentialSource as _;
use hplugin::credential::{CheckRequest, CredentialPresenter, RespondRequest};
use plugin_testkit::same::{self, Args};
use plugin_testkit::{Components, Loaded};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The plugin with everything it has, in the runtime that the test runs in.
pub(crate) fn linked() -> Loaded {
    let all = Components {
        functions: crate::functions::functions(PLUGIN),
        presenters: crate::presenters(),
        sources: crate::sources(PLUGIN),
        cache_backends: crate::cache_backends(),
    };
    all.loaded(PLUGIN).expect("load")
}

fn presenter(name: &str) -> Arc<dyn CredentialPresenter> {
    let mut presenters = linked().presenters.into_iter();
    let found = presenters.find(|p| p.name() == name);
    found.unwrap_or_else(|| panic!("no presenter {name}"))
}

/// The loaded `aws.s3` presenter has the same declaration and gives the same
/// refusals as the one in the plugin itself.
#[tokio::test(flavor = "multi_thread")]
async fn the_s3_presenter_answers_as_it_does_unloaded() {
    let there = presenter("s3");
    let configs = [
        json!({"endpoint": "https://objects.acme.dev", "region": "auto"}),
        json!({}),
        // The presenter refuses the next three.
        json!({"endpoint": "http://objects.acme.dev"}),
        json!({"region": "a/b"}),
        json!({"region": "${read://infra:region}"}),
    ];
    same::presenter(&S3Auth, &*there, &[], &configs).await;

    let asked = |uri: &str| RespondRequest {
        operation: None,
        stdin: HttpHelperRequest::new(uri).encode().expect("encode"),
        material: material(&[("session_token", "SECRET-token")], None),
        config: Some(json!({})),
    };
    for (uri, reason) in [
        (
            "https://objects.acme.dev/k?t=SECRET",
            "the credential signs for AWS's S3 hosts",
        ),
        // The credential covers this URL, but has no key ID.
        (
            "https://acme.s3.eu-west-1.amazonaws.com/k",
            "this credential has no access key id",
        ),
    ] {
        let request = asked(uri);
        let refused = there.respond(&request).await.expect("a refusal");
        let text = String::from_utf8_lossy(&refused);
        assert!(
            text.starts_with(&format!(r#"{{"refused":"{reason}"#)),
            "{text}"
        );
        assert!(!text.contains("SECRET"), "{text}");
        same::result(S3Auth.respond(&request).await, Ok(refused));
    }
}

/// A presentation, a merge and the answer of the helper are what they are in
/// the plugin itself, and so is what each says when it fails.
#[tokio::test(flavor = "multi_thread")]
async fn the_presenter_answers_as_it_does_unloaded() {
    let there = presenter("aws");
    let configs = [
        json!({
            "profile": "ecr", "default": true, "session_name": "ci",
            "role": "arn:aws:iam::1:role/r",
        }),
        json!({}),
        json!({"profile": "ecr", "default": true}),
        json!({"role": "arn:aws:iam::1:role/r", "session_name": "ci"}),
        json!({"role": "${read://infra:role-arn}"}),
        // Refused, each at another place.
        json!({"default": true}),
        json!({"profile": "a]\n[evil"}),
        json!({"profile": "${read://infra:profile}"}),
        json!({"role": "${fiel:token}"}),
    ];
    same::presenter(&Aws, &*there, &[("token", "${id_token}")], &configs).await;
    same::merge(&Aws, &*there, [json!({}), json!({"profile": "ecr"})]).await;
    let whole = [
        ("access_key_id", "AKIA"),
        ("secret_access_key", "SECRET-key"),
        ("session_token", "SECRET-token"),
    ];
    same::respond(&Aws, &*there, material(&whole, Some(1_893_456_000))).await;
    // Half of a pair.
    let half = [("secret_access_key", "SECRET-key")];
    same::respond(&Aws, &*there, material(&half, None)).await;
}

/// heph asks `requires` before `check`. The SDK holds the config to the
/// declaration for both, so either names the setting.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_setting_is_refused_whichever_question_comes_first() {
    let presenter = presenter("aws");
    for (config, names) in [
        (json!({"profil": "ecr"}), "`helper.profil`"),
        (json!({"default": "yes"}), "`helper.default`"),
        (json!({"session_name": 7}), "`helper.session_name`"),
    ] {
        let first = presenter.requires(&config).await.expect_err("refused");
        let first = format!("{first:#}");
        assert!(first.contains(names), "{config}: {first}");
        let check = CheckRequest {
            credential: "//auth:c".to_owned(),
            config,
            env: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        let then = presenter.check(&check).await.expect_err("refused");
        let then = format!("{then:#}");
        assert!(then.contains(names), "{then}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_functions_are_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let tools = ("tools", s("//tools:aws"));
    let account = |id| -> [_; 4] {
        [
            ("account_id", s(id)),
            ("start_url", s("https://acme.awsapps.com/start")),
            ("sso_region", s("eu-west-1")),
            tools.clone(),
        ]
    };
    let role = ("role", s("arn:aws:iam::1:role/r"));
    let calls: &[(&str, Args<'_>)] = &[
        ("sso_profile", &[("profile", s("ecr")), tools.clone()]),
        ("sso_profile", &[("profile", s("ecr"))]),
        ("sso_account", &account("123456789012")),
        ("sso_account", &account("12345678901")),
        ("ecr_login", std::slice::from_ref(&tools)),
        ("ecr_login", &[]),
        ("process", &[]),
        ("process", &[("profile", s("ecr"))]),
        ("process", &[("nope", s("x"))]),
        ("s3_auth", &[("endpoint", s("https://objects.acme.dev"))]),
        ("s3_auth", &[("endpoint", s("http://objects.acme.dev"))]),
        (
            "s3_object",
            &[
                ("name", s("model")),
                ("uri", s("s3://acme-artifacts/models/v7/model.tar.gz")),
                ("region", s("eu-west-1")),
                ("extract", Value::Bool(true)),
            ],
        ),
        ("s3_object", &[("name", s("model")), ("uri", s("s3://b"))]),
        ("web_identity", &[role]),
        ("web_identity", &[]),
    ];
    same::functions(&crate::functions::functions(PLUGIN), &linked(), calls);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_source_has_its_name_and_its_sign_in() {
    let loaded = linked();
    let [source] = loaded.sources.as_slice() else {
        panic!("{loaded:?}");
    };
    let here = SsoAccountSource::new(PLUGIN);
    assert_eq!(source.name(), here.name());
    assert!(source.sign_in().is_some());
}
