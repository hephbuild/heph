//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::{Gcp, GcpAdc, PLUGIN};
use hcore::htvalue::Value;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::kit::testing::material;
use hplugin::credential::{Admission, CredentialPresenter, ServeRequest};
use plugin_testkit::same::{self, Args};
use plugin_testkit::{Components, Loaded};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The plugin with everything it has, in the runtime that the test runs in.
fn linked() -> Loaded {
    let all = Components {
        functions: crate::functions::functions(PLUGIN),
        presenters: crate::presenters(),
        cache_backends: crate::cache_backends(),
        ..Components::default()
    };
    all.loaded(PLUGIN).expect("load")
}

/// The `gs://` backend as heph has it.
pub(crate) fn linked_backend() -> Arc<dyn CacheBackendFactory> {
    let mut backends = linked().cache_backends;
    backends.pop().expect("the plugin's one backend")
}

fn presenters() -> [Arc<dyn CredentialPresenter>; 2] {
    let mut presenters = linked().presenters.into_iter();
    [(); 2].map(|()| presenters.next().expect("the plugin's two presenters"))
}

/// Both presenters check, present and answer as they do in the plugin itself,
/// and say the same when they fail.
#[tokio::test(flavor = "multi_thread")]
async fn the_presenters_answer_as_they_do_unloaded() {
    let [gcp, adc] = presenters();
    let configs = [
        json!({"audience": "aud", "impersonate": "sa@p.iam.gserviceaccount.com"}),
        json!({"audience": "aud"}),
        // Refused, each at another place.
        json!({}),
        json!({"audience": "${read://pkg:aud}"}),
        json!({"audience": "aud", "impersonate": "${read://pkg:sa}"}),
    ];
    same::presenter(&Gcp, &*gcp, &[], &configs).await;
    let token = [("id_token", "SECRET-jwt")];
    for expires in [Some(1_893_456_000), None] {
        same::respond(&Gcp, &*gcp, material(&token, expires)).await;
    }
    let other = [("access_key_id", "SECRET-key")];
    same::respond(&Gcp, &*gcp, material(&other, None)).await;

    same::presenter(&GcpAdc, &*adc, &[], &[json!({})]).await;
}

/// The token endpoint judges and answers each request as in the plugin. No
/// answer here depends on the clock: a token that ended long ago has a second
/// left, and one that ends at no known time has a fixed life.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_endpoint_answers_as_it_does_unloaded() {
    let [_, adc] = presenters();
    let grant = "grant_type=refresh_token&refresh_token=of-this-run";
    let asked = ServeRequest {
        method: "POST".to_owned(),
        path: crate::adc::TOKEN_PATH.to_owned(),
        query: None,
        headers: BTreeMap::new(),
        body: grant.as_bytes().to_vec(),
        secret: "of-this-run".to_owned(),
        material: None,
        material_error: None,
        config: json!({}),
    };
    let with = |material| ServeRequest {
        material: Some(material),
        ..asked.clone()
    };
    let token = [("token", "ya29.tok")];
    let requests = [
        (200, with(material(&token, Some(1)))),
        (200, with(material(&token, None))),
        // Not the kind that it takes.
        (503, with(material(&[("id_token", "j")], None))),
        (
            503,
            ServeRequest {
                material_error: Some("run `heph auth login //auth:gcp`".to_owned()),
                ..asked.clone()
            },
        ),
        (
            401,
            ServeRequest {
                body: b"grant_type=refresh_token&refresh_token=guess".to_vec(),
                ..asked.clone()
            },
        ),
        (
            400,
            ServeRequest {
                // Not UTF-8.
                body: vec![0xff, 0],
                ..asked.clone()
            },
        ),
        (
            405,
            ServeRequest {
                method: "GET".to_owned(),
                ..asked.clone()
            },
        ),
        (
            404,
            ServeRequest {
                path: "/".to_owned(),
                query: Some("recursive=true".to_owned()),
                ..asked.clone()
            },
        ),
    ];
    for (status, request) in requests {
        // heph asks this before it fetches the material.
        let before = ServeRequest {
            material: None,
            material_error: None,
            ..request.clone()
        };
        let judged = GcpAdc.admit(&before).await.expect("admit");
        let refused = match &judged {
            Admission::Refuse(answer) => Some(answer.status),
            Admission::Admit => None,
        };
        same::result(Ok(judged), adc.admit(&before).await);
        // heph has only an admitted request served.
        if let Some(refused) = refused {
            assert_eq!(refused, status);
            continue;
        }
        let served = GcpAdc.serve(&request).await.expect("serve");
        assert_eq!(served.status, status);
        same::result(Ok(served), adc.serve(&request).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_functions_are_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let tools = ("tools", s("//tools:gcloud"));
    let audience = ("audience", s("//iam.googleapis.com/p"));
    let calls: &[(&str, Args<'_>)] = &[
        ("access_token", std::slice::from_ref(&tools)),
        (
            "access_token",
            &[tools.clone(), ("config_helper", Value::Bool(false))],
        ),
        ("access_token", &[tools.clone(), ("ttl", Value::Int(5))]),
        ("access_token", &[]),
        ("token_env", &[]),
        ("token_env", &[("adc", Value::Bool(false))]),
        ("token_env", &[("adc", s("no"))]),
        ("token_env", &[("nope", s("x"))]),
        (
            "workload_identity",
            &[audience.clone(), ("impersonate", s("sa@p"))],
        ),
        ("workload_identity", &[audience]),
        ("workload_identity", &[]),
        ("gcs_auth", &[]),
        ("gcs_auth", &[("endpoint", s("https://gcs.acme.dev:8443"))]),
        ("gcs_auth", &[("endpoint", s("http://gcs.acme.dev"))]),
        (
            "gcs_object",
            &[
                ("name", s("protoc")),
                ("uri", s("gs://acme-tools/protoc/29.3/protoc.tar.gz")),
                ("generation", Value::Int(1_712_345_678_901_234)),
                ("extract", Value::Bool(true)),
            ],
        ),
        ("gcs_object", &[("name", s("protoc")), ("uri", s("gs://b"))]),
    ];
    same::functions(&crate::functions::functions(PLUGIN), &linked(), calls);
}
