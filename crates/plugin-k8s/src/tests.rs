use super::*;
use hplugin::credential::Reservations;
use hplugin::credential::kit::testing::{self, json, material, present_req, respond};

#[test]
fn kubernetes_speaks_the_exec_credential_object() {
    let m = material(&[("token", "t")], Some(1_893_456_000));
    let doc = json(&respond(&Kubernetes, &m, "", None).expect("render"));
    assert_eq!(doc["apiVersion"], "client.authentication.k8s.io/v1beta1");
    assert_eq!(doc["kind"], "ExecCredential");
    assert_eq!(doc["status"]["token"], "t");
    assert_eq!(
        doc["status"]["expirationTimestamp"],
        "2030-01-01T00:00:00+00:00"
    );
}

/// The host holds the presenter to its declaration (D20): the declaration
/// itself, and what a render writes.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let m = material(&[("token", "t")], None);
    for p in presenters() {
        let component = format!("{PLUGIN}.{}", p.name());
        assert_eq!(component, "k8s.kubernetes");
        let decl = p.declaration();
        let res = Reservations::of([(component.as_str(), &decl)]).expect("reservations");
        hplugin::credential::check_declaration(&component, &decl, &res).expect("declaration");
        assert!(decl.responds);
        let rendered = p
            .present(&present_req("//auth:c", serde_json::json!({}), &m))
            .expect("present");
        hplugin::credential::check_rendered(&component, &decl, &res, &rendered).expect("in bounds");
    }
}

/// The presenter writes no document, so a presentation that places the
/// callback nowhere is inert and refused at parse; `${helper:command}` in a
/// presented file or variable is enough.
#[test]
fn the_check_needs_the_callback_placed() {
    let cfg = serde_json::json!({});
    let err = testing::check(
        &Kubernetes,
        cfg.clone(),
        &[],
        &[("kubeconfig", "users: []")],
    )
    .expect_err("no callback");
    assert!(
        format!("{err:#}").contains("put `${helper:command}` and `${helper:args}`"),
        "{err:#}"
    );
    let placed = "command: ${helper:command}\nargs: ${helper:args}";
    for (env, files) in [
        (vec![], vec![("kubeconfig", placed)]),
        (vec![("KUBE_EXEC", placed)], vec![]),
    ] {
        let claims =
            testing::check(&Kubernetes, cfg.clone(), &env, &files).expect("callback placed");
        assert!(claims.is_empty());
    }
}
