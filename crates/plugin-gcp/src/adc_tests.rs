use super::*;
use hplugin::credential::Reservations;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, material, present_req};

/// The presenter declares no helper setting, and decodes none.
#[test]
fn adc_declares_exactly_the_helper_settings_it_decodes() {
    testing::assert_helper_fields_decode::<AdcConfig>(&GcpAdc.declaration().helper_fields);
}

/// The listener is presented by default, and a container runner may not reach
/// it. The warning for that names the opt-out that serves nothing.
#[test]
fn the_unreachable_hint_names_the_opt_out() {
    let decl = GcpAdc.declaration().listener.expect("a listener");
    assert!(
        decl.unreachable_hint.contains("token_env(adc = False)"),
        "{}",
        decl.unreachable_hint
    );
}

const NOW: u64 = 1_800_000_000;
const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn token_post(form: &str) -> ServeRequest {
    ServeRequest {
        method: "POST".to_string(),
        path: TOKEN_PATH.to_string(),
        query: None,
        headers: BTreeMap::new(),
        body: form.as_bytes().to_vec(),
        secret: SECRET.to_string(),
        material: Some(material(&[("token", "ya29.tok")], Some(NOW + 1800))),
        material_error: None,
        config: serde_json::json!({}),
    }
}

fn granted() -> ServeRequest {
    token_post(&format!("grant_type=refresh_token&refresh_token={SECRET}"))
}

/// The answer to `req`, checked against `admit`'s judgement of it without
/// material (as the host asks it, before fetching any): a refusal is the
/// very answer `serve` gives, and only a request answered from the material
/// (the token, or why there is none) is admitted.
fn ask(req: &ServeRequest) -> (u16, String) {
    let r = answer(req, NOW);
    let judged = GcpAdc
        .admit(&ServeRequest {
            material: None,
            material_error: None,
            ..req.clone()
        })
        .expect("admit");
    match &judged {
        Admission::Refuse(refusal) => assert_eq!(refusal, &r, "admit and serve disagree"),
        Admission::Admit => assert!(
            [200, 503].contains(&r.status),
            "admitted a request answered {}",
            r.status
        ),
    }
    (r.status, String::from_utf8(r.body).expect("utf-8"))
}

/// The one request answered from the material is admitted with no material
/// at hand; a guessed secret is refused before any is fetched.
#[test]
fn admit_judges_the_secret_before_any_material() {
    let mut req = granted();
    req.material = None;
    assert_eq!(GcpAdc.admit(&req).expect("admit"), Admission::Admit);
    let guess = ServeRequest {
        material: None,
        ..token_post("grant_type=refresh_token&refresh_token=guess")
    };
    let Admission::Refuse(r) = GcpAdc.admit(&guess).expect("admit") else {
        panic!("a guessed secret was admitted");
    };
    assert_eq!(r.status, 401);
}

fn doc(body: &str) -> serde_json::Value {
    serde_json::from_str(body).expect("json")
}

/// The token endpoint answers a refresh-token grant that carries the
/// listener's secret with the token and its remaining life, as every library
/// reads them. A GET, a missing or wrong secret, or another grant is refused,
/// and the refusal carries no token.
#[test]
fn the_token_endpoint_answers_only_the_presented_secret() {
    let (status, body) = ask(&granted());
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        doc(&body),
        serde_json::json!({
            "access_token": "ya29.tok",
            "expires_in": 1800,
            "token_type": "Bearer",
        })
    );
    let wrong = SECRET.strip_suffix('f').expect("ends in f");
    for (what, req, want) in [
        ("no secret", token_post("grant_type=refresh_token"), 401),
        (
            "another secret",
            token_post(&format!("grant_type=refresh_token&refresh_token={wrong}0")),
            401,
        ),
        (
            "a prefix of it",
            token_post(&format!("grant_type=refresh_token&refresh_token={wrong}")),
            401,
        ),
        (
            "another grant",
            token_post(&format!(
                "grant_type=client_credentials&refresh_token={SECRET}"
            )),
            400,
        ),
        (
            "a listener with no secret",
            ServeRequest {
                secret: String::new(),
                ..token_post("grant_type=refresh_token&refresh_token=")
            },
            401,
        ),
        (
            "GET",
            ServeRequest {
                method: "GET".to_string(),
                ..token_post("")
            },
            405,
        ),
    ] {
        let (status, body) = ask(&req);
        assert_eq!(status, want, "{what}: {body}");
        assert!(!body.contains("ya29"), "{what}: {body}");
        assert!(doc(&body)["error"].is_string(), "{what}: {body}");
    }
}

/// Only `/token` is answered. A GCE metadata server's token path, asked as
/// a metadata client asks it, is a 404 that carries no token, as is any
/// other path, whatever the method.
#[test]
fn every_other_path_is_a_404_without_the_token() {
    let mut metadata = granted();
    metadata.method = "GET".to_string();
    metadata.path = "/computeMetadata/v1/instance/service-accounts/default/token".to_string();
    metadata
        .headers
        .insert("metadata-flavor".to_string(), "Google".to_string());
    let mut cases = vec![("a metadata client", metadata)];
    for path in ["/", "", "/token/", "/tokenx", "/x/token"] {
        let mut req = granted();
        req.path = path.to_string();
        cases.push((path, req));
    }
    for (what, req) in cases {
        let (status, body) = ask(&req);
        assert_eq!(status, 404, "{what:?}: {body}");
        assert!(!body.contains("ya29"), "{what:?}: {body}");
        assert!(body.contains("POST /token"), "{what:?}: {body}");
    }
}

/// `expires_in` is never 0 (a library refuses that), and a token with no
/// reported expiry is given a short one, so the client asks again.
#[test]
fn expires_in_follows_the_material() {
    let m = |at| material(&[("token", "t")], at);
    assert_eq!(expires_in(&m(Some(NOW + 61)), NOW), 61);
    assert_eq!(expires_in(&m(Some(NOW)), NOW), 1);
    assert_eq!(expires_in(&m(Some(NOW - 10)), NOW), 1);
    assert_eq!(expires_in(&m(None), NOW), NO_EXPIRY_SECS);
}

/// No material: the reason the host gave, as a 503 the library reports.
#[test]
fn a_failed_refresh_is_a_503_naming_the_reason() {
    let mut req = granted();
    req.material = None;
    req.material_error = Some("run `heph auth login //auth:gcp`".to_string());
    let (status, body) = ask(&req);
    assert_eq!(status, 503);
    assert!(body.contains("heph auth login //auth:gcp"), "{body}");
    // Material without a token is the same failure, not a panic.
    req.material = Some(material(&[("id_token", "j")], None));
    req.material_error = None;
    assert_eq!(ask(&req).0, 503);
}

/// The declaration passes the host's check, beside the `gcp` presenter's
/// (both name `GOOGLE_APPLICATION_CREDENTIALS`). A render sets that variable
/// to the ADC document and Terraform's variables to empty. The document is
/// exactly the authorized-user one the libraries read, and its refresh goes to
/// the listener with the listener's secret. Without a listener the render is
/// refused, because nothing would answer the address.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let p = GcpAdc;
    let decl = p.declaration();
    let component = format!("{PLUGIN}.{NAME}");
    let gcp = crate::Gcp.declaration();
    let res = Reservations::of([(component.as_str(), &decl), ("gcp", &gcp)]).expect("reservations");
    hplugin::credential::check_declaration(&component, &decl, &res).expect("declaration");
    assert!(!decl.responds, "it answers no helper argv");
    let m = material(&[("token", "t")], None);
    let mut req = present_req("//auth:c", serde_json::json!({}), &m);
    req.listener = Some(ListenerHandle {
        address: "127.0.0.1:4242".to_string(),
        secret: SECRET.to_string(),
    });
    let rendered = p.present(&req).expect("present");
    hplugin::credential::check_rendered(&component, &decl, &res, &rendered).expect("in bounds");
    let adc = req.dir.join(ADC_FILE).to_string_lossy().into_owned();
    assert_eq!(
        rendered.env,
        BTreeMap::from([
            (ADC_ENV.to_string(), adc),
            // Terraform's, ahead of ADC: empty is unset to it.
            ("GCLOUD_KEYFILE_JSON".to_string(), String::new()),
            ("GOOGLE_CLOUD_KEYFILE_JSON".to_string(), String::new()),
            ("GOOGLE_CREDENTIALS".to_string(), String::new()),
            ("GOOGLE_OAUTH_ACCESS_TOKEN".to_string(), String::new()),
        ])
    );
    let file = rendered.files.get(ADC_FILE).expect("the ADC document");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(file).expect("json"),
        serde_json::json!({
            "type": "external_account_authorized_user",
            "client_id": "heph",
            "client_secret": "heph-listener",
            "refresh_token": SECRET,
            "token_url": "http://127.0.0.1:4242/token",
        })
    );
    assert_eq!(rendered.files.len(), 1);
    req.listener = None;
    let e = format!("{:#}", p.present(&req).expect_err("no listener"));
    assert!(e.contains("no listener"), "{e}");
    assert!(!e.contains("ABI"), "names no version: {e}");
}

/// The config is checked at parse: it takes no key, so any is refused; an
/// empty one claims the application default credential.
#[test]
fn the_config_is_checked_at_parse() {
    let check = |config: serde_json::Value| {
        GcpAdc.check(&CheckRequest {
            credential: "//auth:c".to_string(),
            config,
            env: BTreeMap::new(),
            files: BTreeMap::new(),
        })
    };
    let claims = check(serde_json::json!({})).expect("ok");
    assert_eq!(claims, vec![adc_claim()]);
    for bad in [
        serde_json::json!({"project": "p"}),
        serde_json::json!({"email": "a@b.c"}),
        serde_json::json!({"scopes": ["s"]}),
    ] {
        assert!(check(bad.clone()).is_err(), "{bad}");
    }
}
