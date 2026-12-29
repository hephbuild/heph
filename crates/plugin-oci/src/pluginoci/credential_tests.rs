use super::*;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, json, material, present_req, respond};
use hplugin::credential::{
    Reservations, check_declaration, check_merged, check_presented, credential_shim,
};

/// The settings the declaration types for a BUILD file are exactly the ones
/// the presenter decodes, each with the type it decodes.
#[test]
fn docker_declares_exactly_the_helper_settings_it_decodes() {
    testing::assert_helper_fields_decode::<DockerConfig>(&Docker.declaration().helper_fields);
}

fn docker_cfg(registries: &[&str]) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "registries": registries }))
}

fn is_unmatched(r: &anyhow::Result<Vec<u8>>) -> bool {
    matches!(r, Err(e) if e.downcast_ref::<UnmatchedRequest>().is_some())
}

fn docker_cfg_as(registries: &[&str], username: &str) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "registries": registries, "username": username }))
}

#[test]
fn docker_answers_the_registry_it_was_asked_about() {
    let out = respond(
        &Docker,
        &material(&[("token", "t"), ("username", "u")], None),
        "ghcr.io\n",
        None,
    );
    let doc = json(&out.expect("render"));
    assert_eq!(doc["ServerURL"], "ghcr.io");
    assert_eq!(doc["Secret"], "t");
    assert_eq!(doc["Username"], "u");
}

/// A token-only material answers under the configured `username`: the name
/// the registry takes a bearer token under, which the source cannot know.
#[test]
fn a_token_answers_under_the_configured_username() {
    let out = respond(
        &Docker,
        &material(&[("token", "ya29.t")], None),
        "europe-docker.pkg.dev\n",
        docker_cfg_as(&["europe-docker.pkg.dev"], "oauth2accesstoken"),
    );
    let doc = json(&out.expect("render"));
    assert_eq!(doc["Username"], "oauth2accesstoken");
    assert_eq!(doc["Secret"], "ya29.t");
}

/// The material's own username is the identity's: the configured one only
/// stands in for a username the material lacks.
#[test]
fn the_materials_username_wins_over_the_configured_one() {
    let out = respond(
        &Docker,
        &material(&[("password", "p"), ("user", "robot")], None),
        "ghcr.io\n",
        docker_cfg_as(&["ghcr.io"], "x-access-token"),
    );
    let doc = json(&out.expect("render"));
    assert_eq!(doc["Username"], "robot");
    assert_eq!(doc["Secret"], "p");
}

/// Neither a material nor a configured username: refused, never answered
/// under a made-up name (the kind check refuses it earlier; this is the
/// answer's own guard), and the refusal says what to set.
#[test]
fn a_token_without_any_username_is_refused() {
    let err = respond(
        &Docker,
        &material(&[("token", "secret-material")], None),
        "ghcr.io\n",
        docker_cfg(&["ghcr.io"]),
    )
    .expect_err("no username");
    let msg = format!("{err:#}");
    assert!(msg.contains("no username"), "{msg}");
    assert!(msg.contains("username = "), "{msg}");
    assert!(!msg.contains("secret-material"), "{msg}");
}

/// The parse-time half: without a configured `username`, the presenter
/// needs one in the material, so the kind check refuses a bearer source and
/// says what to set; with one, a bearer source passes. Basic material passes
/// either way.
#[test]
fn a_bearer_source_needs_a_configured_username() {
    use hplugin::credential::source::{Yield, check_kind};
    let fields = |names: &[&str]| Yield::Fields(names.iter().map(|n| (*n).to_string()).collect());
    let bearer = fields(&["token"]);
    let basic = fields(&["username", "password"]);

    let bare = Docker
        .requires(&serde_json::json!({"registries": ["ghcr.io"]}))
        .expect("requires");
    let missing = check_kind(&bearer, &bare).expect_err("a bare token");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].name, "username");
    let hint = missing[0].hint.as_deref().expect("a hint");
    assert!(hint.contains("username = \"…\""), "{hint}");
    assert!(hint.contains("oauth2accesstoken") && hint.contains("x-access-token"));
    check_kind(&basic, &bare).expect("basic needs no configured username");

    let named = Docker
        .requires(&serde_json::json!({"registries": ["ghcr.io"], "username": "x-access-token"}))
        .expect("requires");
    check_kind(&bearer, &named).expect("a token, under the configured username");
    check_kind(&basic, &named).expect("basic still");
}

/// An empty configured username is refused at parse.
#[test]
fn the_check_refuses_an_empty_username() {
    let err = testing::check(
        &Docker,
        serde_json::json!({"registries": ["ghcr.io"], "username": " "}),
        &[],
        &[],
    )
    .expect_err("empty username");
    assert!(
        format!("{err:#}").contains("`username` is empty"),
        "{err:#}"
    );
}

/// T-P, the docker half (git's is the auth plugin's).
#[test]
fn printer_matches_requests() {
    let m = material(&[("token", "t"), ("username", "u")], None);
    let docker = |stdin: &str, declared: &[&str]| respond(&Docker, &m, stdin, docker_cfg(declared));

    // Equal to a declared registry; the ServerURL is what was asked.
    let doc = json(&docker("registry.example.com\n", &["registry.example.com"]).expect("match"));
    assert_eq!(doc["ServerURL"], "registry.example.com");
    // Host case-insensitive; one scheme and one trailing slash stripped.
    for asked in [
        "REGISTRY.example.com",
        "https://registry.example.com/",
        "http://registry.example.com",
    ] {
        docker(asked, &["registry.example.com"]).expect(asked);
    }
    // A declared key with a scheme matches its bare host too.
    docker("ghcr.io", &["https://ghcr.io/"]).expect("declared with a scheme");
    // No match, nothing else stripped: a suffix, empty stdin, the port, a
    // trailing dot, userinfo, a path, two slashes, IDN in either direction.
    for (asked, declared) in [
        ("registry.example.com.evil", "registry.example.com"),
        ("", "registry.example.com"),
        ("registry:5000", "registry"),
        ("registry.example.com.", "registry.example.com"),
        ("user@registry.example.com", "registry.example.com"),
        ("registry.example.com/v2", "registry.example.com"),
        ("https://registry.example.com//", "registry.example.com"),
        ("bücher.example", "xn--bcher-kva.example"),
        ("xn--bcher-kva.example", "bücher.example"),
    ] {
        let r = docker(asked, &[declared]);
        assert!(is_unmatched(&r), "{asked:?} vs {declared}: {r:?}");
    }

    // store and erase: success, empty stdout, whatever was asked.
    for op in ["store", "erase"] {
        let out = Docker
            .respond(&RespondRequest {
                operation: Some(op.to_string()),
                stdin: "elsewhere.example\n".to_string(),
                material: m.clone(),
                config: docker_cfg(&["ghcr.io"]),
            })
            .expect("no-op");
        assert!(out.is_empty(), "{op}");
    }
}

#[test]
fn an_unmatched_helper_request_fails_naming_the_declared_ones() {
    let m = material(&[("token", "secret-material")], None);
    let err = respond(
        &Docker,
        &m,
        "evil.example\n",
        docker_cfg(&["ghcr.io", "registry.example.com"]),
    )
    .expect_err("miss");
    let unmatched = err.downcast_ref::<UnmatchedRequest>().expect("typed");
    assert_eq!(unmatched.declared, ["ghcr.io", "registry.example.com"]);
    let msg = format!("{err:#}");
    assert!(msg.contains("evil.example"), "{msg}");
    assert!(msg.contains("ghcr.io, registry.example.com"), "{msg}");
    assert!(!msg.contains("secret-material"), "{msg}");
}

/// A credential renders a section per registry naming its own helper, and
/// its own shim; the config is the merge's.
#[test]
fn docker_presents_its_registries_and_its_own_shim() {
    let m = material(&[("token", "t")], None);
    let r = Docker
        .present(&present_req(
            "//auth:reg",
            serde_json::json!({"registries": ["ghcr.io", "https://Quay.io/"]}),
            &m,
        ))
        .expect("present");
    let helper = credential_shim("heph", "//auth:reg");
    assert!(r.files.is_empty() && r.env.is_empty(), "{r:?}");
    assert_eq!(
        r.sections,
        [("ghcr.io", "ghcr.io"), ("quay.io", "https://Quay.io/")].map(|(claim, registry)| {
            ConfigSection {
                claims: vec![claim.to_string()],
                entries: vec![
                    ("registry".to_string(), registry.to_string()),
                    ("helper".to_string(), helper.clone()),
                ],
            }
        })
    );
    // The executable Docker resolves the entry's helper name to.
    assert_eq!(r.shims, [format!("docker-credential-{helper}")]);
    assert_eq!(r.shims, [credential_shim(DOCKER_SHIM, "//auth:reg")]);
}

/// heph says what the shim is called, and the config names that one: Docker
/// finds no helper under any other name.
#[test]
fn the_helper_is_the_shim_that_heph_named() {
    let config = serde_json::json!({"registries": ["ghcr.io"]});
    let mut req = present_req("//auth:reg", config, &material(&[("token", "t")], None));
    let mut present = |made: &str| {
        req.credential_shims = BTreeMap::from([(DOCKER_SHIM.to_string(), made.to_string())]);
        Docker.present(&req)
    };
    let r = present("docker-credential-other").expect("present");
    assert_eq!(r.shims, ["docker-credential-other"]);
    assert_eq!(section_entry(&r.sections[0], "helper").unwrap(), "other");

    let why = present("other").expect_err("Docker can't call it");
    assert!(format!("{why:#}").contains("`other`"), "{why:#}");
}

fn merge(parts: &[(&str, &[&str])]) -> anyhow::Result<Merged> {
    let m = material(&[("token", "t")], None);
    let parts = parts
        .iter()
        .map(|(credential, registries)| {
            let r = Docker
                .present(&present_req(
                    credential,
                    serde_json::json!({ "registries": registries }),
                    &m,
                ))
                .expect("present");
            hplugin::credential::MergePart {
                credential: (*credential).to_string(),
                sections: r.sections,
            }
        })
        .collect();
    Docker.merge(&MergeRequest {
        dir: "/s/.heph/auth/docker".into(),
        parts,
    })
}

/// Two credentials' registries merge into one config, each registry naming
/// its own credential's helper, in registry order whatever the credentials'
/// order; `DOCKER_CONFIG` names the directory it is merged into.
#[test]
fn docker_merges_every_credentials_registries_into_one_config() {
    let ghcr = credential_shim("heph", "//auth:ghcr");
    let ecr = credential_shim("heph", "//auth:ecr");
    let want = serde_json::json!({"credHelpers": {
        "ghcr.io": ghcr,
        "1.dkr.ecr.eu-west-1.amazonaws.com": ecr,
        "quay.io": ghcr,
    }});
    for parts in [
        [
            ("//auth:ghcr", &["ghcr.io", "quay.io"][..]),
            ("//auth:ecr", &["1.dkr.ecr.eu-west-1.amazonaws.com"][..]),
        ],
        [
            ("//auth:ecr", &["1.dkr.ecr.eu-west-1.amazonaws.com"][..]),
            ("//auth:ghcr", &["quay.io", "ghcr.io"][..]),
        ],
    ] {
        let merged = merge(&parts).expect("merge");
        assert_eq!(json(&merged.files["config.json"]), want);
        assert_eq!(merged.env["DOCKER_CONFIG"], "/s/.heph/auth/docker");
    }
    // One credential listing a registry twice keeps its first spelling.
    let merged = merge(&[("//auth:a", &["ghcr.io", "https://GHCR.io/"])]).expect("one credential");
    assert_eq!(
        json(&merged.files["config.json"]),
        serde_json::json!({"credHelpers": {"ghcr.io": credential_shim("heph", "//auth:a")}})
    );
    assert_eq!(merge(&[]).expect("nothing"), Merged::default());
}

/// One registry from two credentials is refused at the merge too, naming
/// both and the registry: the check's claims refuse it first, at parse.
#[test]
fn docker_refuses_one_registry_from_two_credentials() {
    let err = merge(&[
        ("//auth:ci", &["ghcr.io"]),
        ("//auth:dev", &["https://GHCR.io/"]),
    ])
    .expect_err("one registry, two credentials");
    let msg = format!("{err:#}");
    assert!(
        msg.starts_with("//auth:ci and //auth:dev both present the docker registry `ghcr.io`"),
        "{msg}"
    );
}

/// The host holds the presenter to its declaration (D20): the declaration
/// itself, and what a render writes.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let ps = presenters();
    assert_eq!(ps.len(), 1);
    for p in &ps {
        let component = format!("oci.{}", p.name());
        assert_eq!(component, COMPONENT);
        let decl = p.declaration();
        let res = Reservations::of([(component.as_str(), &decl)]).expect("reservations");
        check_declaration(&component, &decl, &res).expect("declaration");
        assert!(decl.responds);
        let req = present_req(
            "//auth:c",
            serde_json::json!({"registries": ["ghcr.io"]}),
            &material(&[("token", "t")], None),
        );
        let rendered = hcore::blocking::block_on(p.present(&req)).expect("present");
        check_presented(&component, &decl, &res, &rendered, "//auth:c").expect("in bounds");
        let merge = MergeRequest {
            dir: "/s/.heph/auth/docker".into(),
            parts: vec![hplugin::credential::MergePart {
                credential: "//auth:c".to_string(),
                sections: rendered.sections,
            }],
        };
        let merged = hcore::blocking::block_on(p.merge(&merge)).expect("merge");
        check_merged(&component, &decl, &res, &merged).expect("merged in bounds");
    }
}

/// The `docker` subdirectory is the presenter's own: another presenter
/// naming it, in any case, is refused at registration.
#[test]
fn the_docker_subdirectory_is_owned() {
    let decl = Docker.declaration();
    let other = PresenterDecl {
        files: vec!["DOCKER".to_string()],
        ..PresenterDecl::default()
    };
    let res = Reservations::of([(COMPONENT, &decl), ("x.other", &other)]).expect("reservations");
    check_declaration(COMPONENT, &decl, &res).expect("its own subdirectory");
    let err = check_declaration("x.other", &other, &res).expect_err("another's file `DOCKER`");
    assert!(format!("{err:#}").contains(COMPONENT), "{err:#}");
}

/// A presentation with no registry is refused at parse; one with registries
/// claims each, as compared (no scheme, no trailing slash, lowercased).
#[test]
fn the_check_needs_a_registry() {
    let err = testing::check(&Docker, serde_json::json!({"registries": []}), &[], &[])
        .expect_err("no registry");
    assert!(
        format!("{err:#}").contains("at least one entry in `registries`"),
        "{err:#}"
    );
    let claims = testing::check(
        &Docker,
        serde_json::json!({"registries": ["ghcr.io", "https://Quay.io/"]}),
        &[],
        &[],
    )
    .expect("a registry");
    let keys: Vec<&str> = claims.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["ghcr.io", "quay.io"]);
    assert!(
        claims[1]
            .clash
            .starts_with("both present the docker registry `quay.io`"),
        "{:?}",
        claims[1]
    );
}

/// What the auth plugin's helper derive used to refuse for docker: an unknown
/// key, and a deferred value anywhere in the config.
#[test]
fn the_check_refuses_an_unknown_key_and_a_deferred_value() {
    let err = testing::check(
        &Docker,
        serde_json::json!({"registries": ["ghcr.io"], "hosts": ["x"]}),
        &[],
        &[],
    )
    .expect_err("unknown key");
    let msg = format!("{err:#}");
    assert!(msg.contains("oci.docker") && msg.contains("hosts"), "{msg}");

    let err = testing::check(
        &Docker,
        serde_json::json!({"registries": ["${read://pkg:registry}"]}),
        &[],
        &[],
    )
    .expect_err("deferred registry");
    assert!(format!("{err:#}").contains("`registries`"), "{err:#}");
}

/// Moved here from `heph.auth.docker` (G7), unchanged but for the name: the
/// `oci.docker` helper for the registries, which the presenter's own check
/// takes.
#[test]
fn docker_function_is_the_helper_for_its_registries() {
    use hcore::htvalue::Value;
    use hplugin::credential::declare::testing::{call_with, canonical};
    let def = functions("oci")
        .into_iter()
        .find(|d| d.name == "docker")
        .expect("heph.oci.docker");
    assert!(!def.doc.is_empty());
    let got = call_with(
        &def,
        vec![Value::List(vec![Value::String("ghcr.io".to_string())])],
        &[],
    )
    .expect("call");
    assert_eq!(
        canonical(&got),
        serde_json::json!({"helper": {"presenter": "oci.docker", "registries": ["ghcr.io"]}})
    );
    testing::check(
        &Docker,
        serde_json::json!({"registries": ["ghcr.io"]}),
        &[],
        &[],
    )
    .expect("the presenter takes it");

    let missing = call_with(&def, vec![], &[]).expect_err("registries is required");
    assert!(format!("{missing:#}").contains("registries"), "{missing:#}");
    let empty = call_with(&def, vec![Value::List(vec![])], &[]).expect_err("empty registries");
    assert!(
        format!("{empty:#}").contains("must not be empty"),
        "{empty:#}"
    );
}

/// `username` reaches the helper only when passed, so a declaration without
/// it keeps the helper dict, and so the resolution key, it had; with it, the
/// presenter's own check takes the helper.
#[test]
fn docker_function_sets_username_only_when_passed() {
    use hcore::htvalue::Value;
    use hplugin::credential::declare::testing::{call_with, canonical};
    let def = functions("oci")
        .into_iter()
        .find(|d| d.name == "docker")
        .expect("heph.oci.docker");
    let registries = || vec![Value::List(vec![Value::String("ghcr.io".to_string())])];
    let bare = canonical(&call_with(&def, registries(), &[]).expect("call"));
    assert_eq!(
        bare,
        serde_json::json!({"helper": {"presenter": "oci.docker", "registries": ["ghcr.io"]}})
    );
    let named = canonical(
        &call_with(
            &def,
            registries(),
            &[("username", Value::String("oauth2accesstoken".to_string()))],
        )
        .expect("call"),
    );
    assert_eq!(
        named,
        serde_json::json!({"helper": {
            "presenter": "oci.docker",
            "registries": ["ghcr.io"],
            "username": "oauth2accesstoken",
        }})
    );
    testing::check(
        &Docker,
        serde_json::json!({"registries": ["ghcr.io"], "username": "oauth2accesstoken"}),
        &[],
        &[],
    )
    .expect("the presenter takes it");
    let empty = call_with(
        &def,
        registries(),
        &[("username", Value::String(String::new()))],
    )
    .expect_err("an empty username");
    assert!(format!("{empty:#}").contains("`username`"), "{empty:#}");
}
