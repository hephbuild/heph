use super::*;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, json, material, present_req, respond};
use hplugin::credential::{HelperCall, MergePart, Reservations};
use std::path::PathBuf;

/// The one setting the presenter reads (`config_user`) is the one the
/// declaration types for a BUILD file, with the type it reads.
#[test]
fn kubernetes_declares_exactly_the_helper_setting_it_reads() {
    let fields = Kubernetes.declaration().helper_fields;
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, [USER_KEY]);
    let sample = testing::helper_config_sample(&fields);
    assert_eq!(config_user(&sample).expect("reads"), Some("x"));
}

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

/// The host holds the presenter to its declaration. It checks the declaration
/// itself, what a render writes, and what a merge writes.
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
        assert!(decl.uniform_claims);
        for config in [
            serde_json::json!({}),
            serde_json::json!({"user": "deployer"}),
        ] {
            let req = present_req("//auth:c", config, &m);
            let rendered = hcore::blocking::block_on(p.present(&req)).expect("present");
            hplugin::credential::check_rendered(&component, &decl, &res, &rendered)
                .expect("in bounds");
            let merge = MergeRequest {
                dir: "/s/.heph/auth/x/kubernetes".into(),
                parts: vec![MergePart {
                    credential: "//auth:c".to_string(),
                    sections: rendered.sections,
                }],
            };
            let merged = hcore::blocking::block_on(p.merge(&merge)).expect("merge");
            hplugin::credential::check_merged(&component, &decl, &res, &merged)
                .expect("merged in bounds");
        }
    }
}

/// A helper with no `user` writes no document. A presentation that places the
/// callback nowhere then does nothing, so it is refused at parse.
/// `${helper:command}` in a presented file or variable is enough.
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
    // And it renders nothing of its own.
    let r = Kubernetes
        .present(&present_req("//auth:c", cfg, &material(&[], None)))
        .expect("present");
    assert_eq!(r, Rendered::default());
}

/// The presenter reads only `user`, so any other key in the helper is refused,
/// and the error names it. A `user` that is empty, not a string, or a deferred
/// value is refused too.
#[test]
fn the_check_refuses_a_bad_config() {
    let placed = "command: ${helper:command}\nargs: ${helper:args}";
    for (config, want) in [
        (serde_json::json!({"hosts": ["x"]}), "`hosts`"),
        (
            serde_json::json!({"user": "u", "audience": "a"}),
            "`audience`",
        ),
        (serde_json::json!({"user": ""}), "`user` must not be empty"),
        (serde_json::json!({"user": 1}), "`user` must be a string"),
        (
            serde_json::json!({"user": "${read://infra:user}"}),
            "`user`",
        ),
    ] {
        let err = testing::check(&Kubernetes, config.clone(), &[], &[("kubeconfig", placed)])
            .expect_err("a bad config");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("k8s.kubernetes") && msg.contains(want),
            "{config}: {msg}"
        );
    }
}

/// A `user` is claimed, byte for byte. When two credentials of one consumer
/// claim the same one, the host refuses them with this sentence and names both.
#[test]
fn the_check_claims_the_user() {
    let claims = testing::check(
        &Kubernetes,
        serde_json::json!({"user": "Deployer"}),
        &[],
        &[],
    )
    .expect("a user needs no callback placed");
    let [claim] = claims.as_slice() else {
        panic!("one claim: {claims:?}")
    };
    assert_eq!(claim.key, "Deployer");
    assert_eq!(claim.label, "Deployer");
    assert!(
        claim
            .clash
            .starts_with("both present the kubeconfig user `Deployer`"),
        "{}",
        claim.clash
    );
}

/// What `credential` renders for `user`, through a helper whose argv names
/// the credential, as the host's does.
fn part(credential: &str, user: &str) -> MergePart {
    let mut req = present_req(
        credential,
        serde_json::json!({ "user": user }),
        &material(&[("token", "t")], None),
    );
    req.helper = Some(HelperCall {
        command: PathBuf::from("/opt/heph bin/heph"),
        args: vec![
            "__auth-helper".to_string(),
            "k8s.kubernetes".to_string(),
            credential.to_string(),
        ],
    });
    let r = Kubernetes.present(&req).expect("present");
    assert!(r.env.is_empty() && r.files.is_empty(), "{r:?}");
    MergePart {
        credential: credential.to_string(),
        sections: r.sections,
    }
}

fn merge(parts: Vec<MergePart>) -> anyhow::Result<Merged> {
    Kubernetes.merge(&MergeRequest {
        dir: "/s/.heph/auth/x/kubernetes".into(),
        parts,
    })
}

/// The user stanza kubectl reads for `user`, calling back for `credential`.
fn user_stanza(user: &str, credential: &str) -> serde_json::Value {
    serde_json::json!({
        "name": user,
        "user": {"exec": {
            "apiVersion": "client.authentication.k8s.io/v1beta1",
            "command": "/opt/heph bin/heph",
            "args": ["__auth-helper", "k8s.kubernetes", credential],
            "interactiveMode": "Never",
        }},
    })
}

/// One credential: a users-only kubeconfig holding its user, whose `exec`
/// runs its callback argv non-interactively, and `KUBECONFIG` naming it.
#[test]
fn one_credential_is_one_user_in_one_kubeconfig() {
    let merged = merge(vec![part("//auth:onprem", "onprem-deployer")]).expect("merge");
    assert_eq!(
        merged.env,
        BTreeMap::from([(
            "KUBECONFIG".to_string(),
            "/s/.heph/auth/x/kubernetes/kubeconfig".to_string()
        )])
    );
    assert_eq!(
        merged.files.keys().collect::<Vec<_>>(),
        [KUBECONFIG_FILE],
        "one file"
    );
    assert_eq!(
        json(&merged.files[KUBECONFIG_FILE]),
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "users": [user_stanza("onprem-deployer", "//auth:onprem")],
        })
    );
    assert_eq!(merge(Vec::new()).expect("nothing"), Merged::default());
}

/// Two credentials: one kubeconfig holding both users, in user order
/// whatever the credentials' order, each calling back for its own
/// credential, and one `KUBECONFIG`.
#[test]
fn two_credentials_merge_into_one_kubeconfig() {
    let want = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Config",
        "users": [
            user_stanza("eks-prod", "//auth:eks"),
            user_stanza("gke-prod", "//auth:gke"),
        ],
    });
    for parts in [
        vec![
            part("//auth:gke", "gke-prod"),
            part("//auth:eks", "eks-prod"),
        ],
        vec![
            part("//auth:eks", "eks-prod"),
            part("//auth:gke", "gke-prod"),
        ],
    ] {
        let merged = merge(parts).expect("merge");
        assert_eq!(merged.files.len(), 1);
        assert_eq!(json(&merged.files[KUBECONFIG_FILE]), want);
        assert_eq!(merged.env.len(), 1);
        assert_eq!(
            merged.env["KUBECONFIG"],
            "/s/.heph/auth/x/kubernetes/kubeconfig"
        );
    }
}

/// The merge also refuses one user from two credentials, and names both and the
/// user. The check's claims refuse it earlier, at parse.
#[test]
fn one_user_from_two_credentials_is_refused() {
    let err = merge(vec![
        part("//auth:ci", "deployer"),
        part("//auth:dev", "deployer"),
    ])
    .expect_err("one user, two credentials");
    let msg = format!("{err:#}");
    assert!(
        msg.starts_with("//auth:ci and //auth:dev both present the kubeconfig user `deployer`"),
        "{msg}"
    );
    // Names differing only by case are two users to kubectl.
    merge(vec![
        part("//auth:ci", "deployer"),
        part("//auth:dev", "Deployer"),
    ])
    .expect("two users");
}

/// The user's name is the author's text, not YAML or template syntax: each
/// near miss comes back as written from the kubeconfig kubectl parses.
#[test]
fn the_user_name_is_written_as_given() {
    for user in [
        "a: b",
        "- x",
        "#c",
        "\"quoted\"",
        "it's",
        "${token}",
        "$$",
        "multi\nline",
        "tab\there",
        "ünïcode",
        "null",
        "123",
    ] {
        let merged = merge(vec![part("//auth:c", user)]).expect("merge");
        let doc = json(&merged.files[KUBECONFIG_FILE]);
        assert_eq!(doc["users"][0]["name"], user, "{user:?}");
    }
}
