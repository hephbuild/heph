use super::*;
use hplugin::credential::kit::testing::{json, material, present_req, respond};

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
    for p in presenters() {
        assert_eq!(p.name(), PLUGIN, "the plugin's unnamed component");
        let decl = p.declaration();
        hplugin::credential::check_declaration(PLUGIN, &decl).expect("declaration");
        assert!(decl.responds);
        let rendered = p
            .present(&present_req("//auth:c", cfg.clone(), &m))
            .expect("present");
        hplugin::credential::check_rendered(PLUGIN, &decl, &rendered).expect("in bounds");
    }
}
