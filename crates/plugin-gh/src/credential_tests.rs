use super::*;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, material, present_req, respond, text};
use hplugin::credential::{Reservations, check_declaration, check_merged, check_rendered};

/// The settings the declaration types for a BUILD file are exactly the ones
/// the presenter decodes, each with the type it decodes.
#[test]
fn git_declares_exactly_the_helper_settings_it_decodes() {
    testing::assert_helper_fields_decode::<GitConfig>(&Git.declaration().helper_fields);
}

fn git_cfg(hosts: &[&str]) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "hosts": hosts }))
}

fn is_unmatched(r: &anyhow::Result<Vec<u8>>) -> bool {
    matches!(r, Err(e) if e.downcast_ref::<UnmatchedRequest>().is_some())
}

fn res() -> Reservations {
    let decl = Git.declaration();
    Reservations::of([(COMPONENT, &decl)]).expect("reservations")
}

#[test]
fn git_frames_key_values_and_echoes_the_hosts_it_was_asked_about() {
    let out = text(respond(
        &Git,
        &material(&[("token", "t")], Some(1_893_456_000)),
        "protocol=https\nhost=github.com\n\n",
        None,
    ));
    assert_eq!(
        out,
        "protocol=https\nhost=github.com\nusername=x-access-token\npassword=t\npassword_expiry_utc=1893456000\n\n"
    );
}

#[test]
fn git_output_always_ends_with_the_blank_line_that_terminates_it() {
    let out = text(respond(&Git, &material(&[("token", "t")], None), "", None));
    assert!(out.ends_with("\n\n"), "{out:?}");
}

/// The git helper answers only a request for `https` and a declared host. The
/// docker helper's test is with the `oci.docker` presenter.
#[test]
fn printer_matches_requests() {
    let m = material(&[("token", "t")], None);
    let git = |stdin: &str, declared: &[&str]| respond(&Git, &m, stdin, git_cfg(declared));

    // https and a declared host; unknown request keys ignored.
    let out = text(git(
        "protocol=https\nhost=github.com\npath=o/r.git\nwwwauth[]=Basic realm=x\ncapability[]=authtype\n\n",
        &["github.com"],
    ));
    assert!(
        out.starts_with("protocol=https\nhost=github.com\nusername="),
        "{out:?}"
    );
    git("protocol=https\nhost=GitHub.com\n\n", &["github.com"]).expect("case folded");
    // A near-miss host, a port, plain http, an empty host: no match.
    for stdin in [
        "protocol=https\nhost=github.comx\n\n",
        "protocol=https\nhost=github.com:8443\n\n",
        "protocol=http\nhost=github.com\n\n",
        "protocol=https\nhost=\n\n",
        "host=github.com\n\n",
    ] {
        let r = git(stdin, &["github.com"]);
        assert!(is_unmatched(&r), "{stdin:?}: {r:?}");
    }
    // CRLF, EOF with no blank line, and bare LF all match.
    for stdin in [
        "protocol=https\r\nhost=github.com\r\n\r\n",
        "protocol=https\nhost=github.com",
        "protocol=https\nhost=github.com\n",
    ] {
        let out = text(git(stdin, &["github.com"]));
        assert!(
            out.starts_with("protocol=https\nhost=github.com\n"),
            "{stdin:?}: {out:?}"
        );
    }
    // Refused, saying which: host twice, a line with no `=`, a NUL byte.
    for (stdin, says) in [
        (
            "protocol=https\nhost=a.com\nhost=github.com\n\n",
            "`host` twice",
        ),
        (
            "protocol=https\nhost=github.com\nnonsense\n\n",
            "has no `=`",
        ),
        ("protocol=https\nhost=github.com\0\n\n", "NUL byte"),
    ] {
        let r = git(stdin, &["github.com"]);
        let err = r.expect_err(stdin);
        assert!(err.downcast_ref::<UnmatchedRequest>().is_none(), "{err:#}");
        assert!(format!("{err:#}").contains(says), "{stdin:?}: {err:#}");
    }

    // store and erase: success, empty stdout.
    for op in ["store", "erase"] {
        let out = Git
            .respond(&RespondRequest {
                operation: Some(op.to_string()),
                stdin: "protocol=https\nhost=elsewhere\n\n".to_string(),
                material: m.clone(),
                config: git_cfg(&["github.com"]),
            })
            .expect("no-op");
        assert!(out.is_empty(), "{op}");
    }
}

#[test]
fn an_unmatched_helper_request_fails_naming_the_declared_ones() {
    let m = material(&[("token", "secret-material")], None);
    let err = respond(
        &Git,
        &m,
        "protocol=https\nhost=gitlab.com\n\n",
        git_cfg(&["github.com", "gitlab.example.com"]),
    )
    .expect_err("miss");
    let msg = format!("{err:#}");
    let unmatched = err.downcast_ref::<UnmatchedRequest>().expect("typed");
    assert_eq!(unmatched.declared, ["github.com", "gitlab.example.com"]);
    assert!(msg.contains("https://gitlab.com"), "{msg}");
    assert!(msg.contains("github.com, gitlab.example.com"), "{msg}");
    assert!(!msg.contains("secret-material"), "{msg}");
}

#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let res = res();
    check_declaration(COMPONENT, &Git.declaration(), &res).expect("declaration");
    let m = material(&[("token", "t")], None);
    let cfg = serde_json::json!({"hosts": ["github.com", "gitlab.com"]});
    let rendered = Git
        .present(&present_req("//auth:c", cfg, &m))
        .expect("present");
    check_rendered(COMPONENT, &Git.declaration(), &res, &rendered).expect("declared");
}

#[test]
fn git_presents_one_helper_per_host_through_the_environment() {
    let m = material(&[("token", "t")], None);
    let r = Git
        .present(&present_req(
            "//auth:gh",
            serde_json::json!({"hosts": ["github.com"]}),
            &m,
        ))
        .expect("present");
    assert!(r.env.is_empty(), "the environment is the merge's");
    let merged = Git
        .merge(&merge_req(vec![("//auth:gh", r.sections)]))
        .expect("merge");
    check_merged(COMPONENT, &Git.declaration(), &res(), &merged).expect("declared");
    assert!(merged.files.is_empty(), "no gitconfig is written");
    assert_eq!(
        merged.env,
        BTreeMap::from([
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                "credential.https://github.com.helper".to_string()
            ),
            (
                "GIT_CONFIG_VALUE_0".to_string(),
                "!/usr/local/bin/heph __auth-helper x".to_string()
            ),
        ])
    );
}

fn merge_req(parts: Vec<(&str, Vec<ConfigSection>)>) -> MergeRequest {
    MergeRequest {
        dir: std::path::PathBuf::from("/s/.heph/auth/consumer"),
        parts: parts
            .into_iter()
            .map(|(credential, sections)| hplugin::credential::MergePart {
                credential: credential.to_string(),
                sections,
            })
            .collect(),
    }
}

fn section(host: &str, helper: &str) -> ConfigSection {
    ConfigSection {
        claims: vec![host_claim(host)],
        entries: vec![
            (HOST_ENTRY.to_string(), host.to_string()),
            (HELPER_ENTRY.to_string(), helper.to_string()),
        ],
    }
}

/// Two credentials' hosts merge into one indexed set, in host order whatever
/// order the credentials came in, each host pointing at its own credential's
/// helper; one credential listing a host twice keeps its first spelling.
#[test]
fn git_merges_every_credentials_hosts_into_one_indexed_set() {
    let merged = Git
        .merge(&merge_req(vec![
            (
                "//auth:dotcom",
                vec![section("github.com", "!a"), section("GitHub.com", "!a")],
            ),
            ("//auth:ghe", vec![section("ghe.corp.example", "!b")]),
        ]))
        .expect("merge");
    let want: BTreeMap<String, String> = [
        ("GIT_CONFIG_COUNT", "2"),
        (
            "GIT_CONFIG_KEY_0",
            "credential.https://ghe.corp.example.helper",
        ),
        ("GIT_CONFIG_VALUE_0", "!b"),
        ("GIT_CONFIG_KEY_1", "credential.https://github.com.helper"),
        ("GIT_CONFIG_VALUE_1", "!a"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(merged.env, want);
}

/// One host from two credentials is refused by the merge too, naming both,
/// whatever case each spells it in; and the check claims every host, so the
/// host refuses it at parse first.
#[test]
fn one_host_from_two_credentials_is_refused_naming_both() {
    let err = Git
        .merge(&merge_req(vec![
            ("//auth:ci", vec![section("github.com", "!a")]),
            ("//auth:dev", vec![section("GitHub.com", "!b")]),
        ]))
        .expect_err("one host, two credentials");
    let err = format!("{err:#}");
    assert!(err.contains("//auth:ci and //auth:dev"), "{err}");
    assert!(err.contains("`github.com`"), "{err}");

    let claims = testing::check(
        &Git,
        serde_json::json!({"hosts": ["GitHub.com", "ghe.corp.example"]}),
        &[],
        &[],
    )
    .expect("valid");
    let keys: Vec<&str> = claims.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["github.com", "ghe.corp.example"]);
}

/// The check needs at least one host, and refuses an unknown key and a deferred
/// value.
#[test]
fn the_check_refuses_no_hosts_an_unknown_key_and_a_deferred_value() {
    let check = |cfg: serde_json::Value| testing::check(&Git, cfg, &[], &[]);
    check(serde_json::json!({"hosts": ["github.com"]})).expect("valid");

    let err = check(serde_json::json!({})).expect_err("no hosts");
    assert!(
        format!("{err:#}").contains("at least one entry in `hosts`"),
        "{err:#}"
    );
    let err = check(serde_json::json!({"hosts": []})).expect_err("empty hosts");
    assert!(
        format!("{err:#}").contains("at least one entry in `hosts`"),
        "{err:#}"
    );

    let err = check(serde_json::json!({"hosts": ["github.com"], "registries": ["x"]}))
        .expect_err("unknown key");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("gh.git") && msg.contains("registries"),
        "{msg}"
    );

    let err = check(serde_json::json!({"hosts": ["${read://pkg:host}"]})).expect_err("deferred");
    assert!(format!("{err:#}").contains("gh.git"), "{err:#}");
}
