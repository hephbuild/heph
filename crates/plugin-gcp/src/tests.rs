use super::*;
use hplugin::credential::Reservations;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, json, material, present_req, respond};

/// The settings the declaration types for a BUILD file are exactly the ones
/// the presenter decodes, each with the type it decodes.
#[test]
fn gcp_declares_exactly_the_helper_settings_it_decodes() {
    testing::assert_helper_fields_decode::<GcpConfig>(&Gcp.declaration().helper_fields);
}

#[test]
fn gcp_speaks_the_executable_sourced_contract() {
    let m = material(&[("id_token", "jwt")], Some(1_893_456_000));
    let doc = json(&respond(&Gcp, &m, "", None).expect("render"));
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["success"], true);
    assert_eq!(doc["token_type"], "urn:ietf:params:oauth:token-type:jwt");
    assert_eq!(doc["id_token"], "jwt");
    // A Unix timestamp here, unlike AWS's RFC 3339 — the two protocols
    // genuinely differ and getting it wrong fails inside the SDK.
    assert_eq!(doc["expiration_time"], 1_893_456_000u64);
}

/// The host holds the presenter to its declaration (D20): the declaration
/// itself, and what a render writes.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let cfg = serde_json::json!({
        "audience": "aud",
        "impersonate": "sa@p.iam.gserviceaccount.com",
    });
    let m = material(&[("id_token", "j")], None);
    // `gcp.adc` has its own (`adc_tests.rs`).
    for p in presenters().into_iter().filter(|p| p.name() == PLUGIN) {
        let decl = p.declaration();
        let res = Reservations::of([(PLUGIN, &decl)]).expect("reservations");
        hplugin::credential::check_declaration(PLUGIN, &decl, &res).expect("declaration");
        assert!(decl.responds);
        let req = present_req("//auth:c", cfg.clone(), &m);
        let rendered = hcore::blocking::block_on(p.present(&req)).expect("present");
        hplugin::credential::check_rendered(PLUGIN, &decl, &res, &rendered).expect("in bounds");
    }
}

/// E7: the project, region and zone variables select content. With the gcp
/// presenter registered, no presenter may declare one, in any case.
#[test]
fn the_project_variables_are_content_selectors() {
    let gcp = Gcp.declaration();
    for sel in GCP_CONTENT_SELECTORS {
        let lower = sel.to_ascii_lowercase();
        let other = PresenterDecl {
            env: hplugin::credential::kit::exact(&[lower.as_str()]),
            ..PresenterDecl::default()
        };
        let res = Reservations::of([(PLUGIN, &gcp), ("x.other", &other)]).expect("reservations");
        let err = hplugin::credential::check_declaration("x.other", &other, &res)
            .expect_err("a content selector");
        assert!(
            format!("{err:#}").contains("selects content"),
            "{sel}: {err:#}"
        );
    }
}

/// A presentation with no `audience` is refused at parse.
#[test]
fn the_check_needs_an_audience() {
    let err = testing::check(&Gcp, serde_json::json!({}), &[], &[]).expect_err("no audience");
    assert!(
        format!("{err:#}").contains("needs an `audience`"),
        "{err:#}"
    );
    let claims = testing::check(&Gcp, serde_json::json!({"audience": "aud"}), &[], &[])
        .expect("an audience");
    // Whatever the audience: a process has one application default
    // credential, so every presentation claims the same key.
    let other = testing::check(&Gcp, serde_json::json!({"audience": "other"}), &[], &[])
        .expect("an audience");
    assert_eq!(claims, [adc_claim()]);
    assert_eq!(claims, other);
    // A template naming the ADC itself claims it too.
    let env_claim = Gcp.declaration().env_claim.expect("an env claim");
    assert_eq!(env_claim.claim, Some(adc_claim()));
    assert_eq!(env_claim.names, GCP_ADC_ENV);
}

/// What the auth plugin's helper derive used to refuse for gcp: an unknown
/// key, and a deferred value in the `audience` (rendered into the document
/// unresolved otherwise).
#[test]
fn the_check_refuses_an_unknown_key_and_a_deferred_audience() {
    let err = testing::check(
        &Gcp,
        serde_json::json!({"audience": "aud", "hosts": ["x"]}),
        &[],
        &[],
    )
    .expect_err("unknown key");
    let msg = format!("{err:#}");
    assert!(msg.contains("gcp") && msg.contains("hosts"), "{msg}");

    let err = testing::check(
        &Gcp,
        serde_json::json!({"audience": "${read://pkg:aud}"}),
        &[],
        &[],
    )
    .expect_err("deferred audience");
    assert!(format!("{err:#}").contains("`audience`"), "{err:#}");
}
