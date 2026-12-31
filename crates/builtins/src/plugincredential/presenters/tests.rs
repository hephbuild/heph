use super::*;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{call, material, present_req};
use hplugin::credential::{
    MergePart, Reservations, UnknownPresentRef, check_declaration, check_merged, check_rendered,
    read_request,
};
use std::path::{Path, PathBuf};

/// The reservations of every builtin presenter together, as the engine
/// holds them.
fn res() -> Reservations {
    let decls: Vec<(String, PresenterDecl)> = presenters()
        .iter()
        .map(|p| (format!("{AUTH_PLUGIN}.{}", p.name()), p.declaration()))
        .collect();
    Reservations::of(decls.iter().map(|(c, d)| (c.as_str(), d))).expect("reservations")
}

/// The host bounds the helper request body. Exactly 64 KiB is accepted. One
/// byte more, or a body that is not UTF-8, is refused, and the error says which.
/// Each plugin tests the request grammar of its own presenters.
#[test]
fn the_helper_request_body_is_bounded() {
    let max = hplugin::credential::HELPER_STDIN_MAX;
    assert_eq!(
        read_request(&vec![b'a'; max][..])
            .expect("at the bound")
            .len(),
        max
    );
    let over = read_request(&vec![b'a'; max + 1][..]).expect_err("over");
    assert!(format!("{over:#}").contains("bound"), "{over:#}");
    let bad = read_request(&[0xff, 0xfe][..]).expect_err("not utf-8");
    assert!(format!("{bad:#}").contains("UTF-8"), "{bad:#}");
}

// ---------------------------------------------------------------------------
// Declarations and renders against the host's rules.
// ---------------------------------------------------------------------------

#[test]
fn every_builtin_declaration_passes_the_host_check() {
    let ps = presenters();
    let names: Vec<_> = ps.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["template", "netrc"]);
    let res = res();
    for p in &ps {
        let component = format!("{AUTH_PLUGIN}.{}", p.name());
        check_declaration(&component, &p.declaration(), &res).unwrap_or_else(|e| {
            panic!("{component}: {e:#}");
        });
    }
}

/// The shim a presenter's `shims` names (e.g. a container tool's) execs the
/// helper argv with the tool's own arguments.
#[test]
fn a_shim_execs_the_helper_argv() {
    assert_eq!(
        shim_script(&call()),
        "#!/bin/sh\nexec /usr/local/bin/heph __auth-helper x \"$@\"\n"
    );
}

#[test]
fn template_presenter_renders_files_that_name_each_other() {
    let m = material(&[("token", "tok")], None);
    let cfg = serde_json::json!({
        "files": {"a": "${file:b}", "b": "${token}"},
        "env": {"TOOL_CONFIG": "${file:a}"},
    });
    let r = Template
        .present(&present_req("//auth:k", cfg, &m))
        .expect("present");
    assert_eq!(r.files["b"], b"tok");
    assert_eq!(r.files["a"], b"/s/.heph/auth/c/b");
    assert_eq!(r.env["TOOL_CONFIG"], "/s/.heph/auth/c/a");
    // The presenter is templated, so the host checks its names at render.
    check_rendered(TEMPLATE_COMPONENT, &Template.declaration(), &res(), &r).expect("in bounds");

    let err = Template
        .present(&present_req(
            "//auth:k",
            serde_json::json!({"files": {"a": "${tokn}"}}),
            &m,
        ))
        .expect_err("unknown field");
    assert!(
        hcore::hmemoizer::find::<UnknownPresentRef>(&err).is_some(),
        "{err:#}"
    );
    assert!(format!("{err:#}").contains("presented file `a`"), "{err:#}");
}

const TEMPLATE_COMPONENT: &str = hplugin::credential::TEMPLATE_PRESENTER;

// ---------------------------------------------------------------------------
// Merges. Each plugin tests the merge of its own presenters.
// ---------------------------------------------------------------------------

fn merge_req(parts: Vec<MergePart>) -> MergeRequest {
    MergeRequest {
        dir: PathBuf::from("/s/.heph/auth"),
        parts,
    }
}

fn netrc_part(credential: &str, machines: &[&str]) -> MergePart {
    let m = material(&[("u", "user"), ("p", "pass")], None);
    let cfg = serde_json::json!({
        "machines": machines,
        "login": "${netrc:u}",
        "password": "${netrc:p}",
    });
    let r = Netrc
        .present(&present_req(credential, cfg, &m))
        .expect("present");
    check_rendered("auth.netrc", &Netrc.declaration(), &res(), &r).expect("declared");
    MergePart {
        credential: credential.to_string(),
        sections: r.sections,
    }
}

#[test]
fn netrc_merge_writes_every_machine_in_order() {
    let parts = vec![
        netrc_part("//auth:b", &["b.example"]),
        netrc_part("//auth:a", &["A.example", "c.example"]),
    ];
    let merged = Netrc.merge(&merge_req(parts)).expect("merge");
    check_merged("auth.netrc", &Netrc.declaration(), &res(), &merged).expect("declared");
    assert_eq!(
        String::from_utf8(merged.files[NETRC_MERGED_NAME].clone()).expect("utf-8"),
        "machine A.example login user password pass\n\
         machine b.example login user password pass\n\
         machine c.example login user password pass\n"
    );
    assert_eq!(merged.env[NETRC_ENV], "/s/.heph/auth/netrc");
}

#[test]
fn netrc_merge_refuses_a_machine_two_credentials_present() {
    let parts = vec![
        netrc_part("//auth:a", &["Git.example"]),
        netrc_part("//auth:b", &["git.example"]),
    ];
    let msg = format!("{:#}", Netrc.merge(&merge_req(parts)).expect_err("clash"));
    assert!(
        msg.contains("//auth:a and //auth:b both present the netrc machine `git.example`"),
        "{msg}"
    );
}

#[test]
fn netrc_presents_its_own_file_and_refuses_a_bad_token() {
    let m = material(&[("u", "user"), ("p", "pa ss")], None);
    let cfg = serde_json::json!({
        "machines": ["x.example"],
        "login": "${u}",
        "password": "${p}",
    });
    let msg = format!(
        "{:#}",
        Netrc
            .present(&present_req("//auth:n", cfg, &m))
            .expect_err("whitespace")
    );
    assert!(
        msg.contains("the netrc `password` holds whitespace"),
        "{msg}"
    );
    assert!(!msg.contains("pa ss"), "{msg}");
}

// ---------------------------------------------------------------------------
// The template renderer.
// ---------------------------------------------------------------------------

#[test]
fn template_rendering_resolves_fields_files_and_the_helper_argv() {
    let material = material(&[("token", "tok")], None);
    let files = BTreeMap::from([("kc".to_string(), PathBuf::from("/s/.heph/auth/a/kc"))]);
    let helper = HelperCall {
        command: PathBuf::from("/usr/local/bin/heph"),
        args: vec!["__auth-helper".to_string(), "fixture.helper".to_string()],
    };
    let deferred = BTreeMap::from([("//infra:role".to_string(), "role:1/deployer".to_string())]);
    let pkg = PkgBuf::from("auth");
    let ctx = RenderCtx {
        material: &material,
        helper: None,
        deferred: &deferred,
        pkg: &pkg,
    };
    assert_eq!(
        render("Bearer ${token}", &ctx, &files).expect("render"),
        "Bearer tok"
    );
    // A deferred value, such as a role an infrastructure tool created. The host
    // resolves it before the presentation is rendered.
    assert_eq!(
        render("${read://infra:role}", &ctx, &files).expect("render"),
        "role:1/deployer"
    );
    assert_eq!(
        render("${file:kc}", &ctx, &files).expect("render"),
        "/s/.heph/auth/a/kc"
    );
    let err = render("${helper:command}", &ctx, &files).expect_err("no helper");
    assert!(err.downcast_ref::<UnknownPresentRef>().is_some(), "{err:#}");
    let with_helper = RenderCtx {
        helper: Some(&helper),
        ..ctx
    };
    assert_eq!(
        render("${helper:command}", &with_helper, &files).expect("render"),
        "/usr/local/bin/heph"
    );
    assert_eq!(
        render("${helper:args}", &with_helper, &files).expect("render"),
        r#"["__auth-helper","fixture.helper"]"#
    );
    // An unknown field is an error that names the fields the source yielded.
    // It does not become an empty string.
    let err = render("${nope}", &with_helper, &files).expect_err("must fail");
    assert!(format!("{err:#}").contains("token"), "{err:#}");
}

/// `${netrc:<field>}` renders a field that is one netrc token and refuses one
/// that is not. The error names the field and never the value.
#[test]
fn a_netrc_token_that_is_not_one_is_refused_by_field_name() {
    let secret = "s3cr3t";
    let space = format!("a {secret}");
    let newline = format!("{secret}\nmachine evil");
    let tab = format!("{secret}\t");
    let quote = format!("\"{secret}");
    let material = material(
        &[
            ("ok", "tok"),
            ("empty", ""),
            ("space", &space),
            ("newline", &newline),
            ("tab", &tab),
            ("quote", &quote),
        ],
        None,
    );
    let deferred = BTreeMap::new();
    let pkg = PkgBuf::from("auth");
    let ctx = RenderCtx {
        material: &material,
        helper: None,
        deferred: &deferred,
        pkg: &pkg,
    };
    let files = BTreeMap::new();
    assert_eq!(
        render("password ${netrc:ok}", &ctx, &files).expect("render"),
        "password tok"
    );
    for (field, want) in [
        ("empty", "`empty` is empty"),
        ("space", "`space` holds whitespace"),
        ("newline", "`newline` holds whitespace"),
        ("tab", "`tab` holds whitespace"),
        ("quote", "`quote` starts with `\"`"),
    ] {
        let err = render(&format!("password ${{netrc:{field}}}"), &ctx, &files).expect_err(field);
        let text = format!("{err:#}");
        assert!(text.contains(want), "{field}: {text}");
        assert!(!text.contains(secret), "{field} quotes its value: {text}");
    }
    // A bare `${field}` renders any value: only the netrc kind has the rule.
    assert_eq!(
        render("${space}", &ctx, &files).expect("render"),
        format!("a {secret}")
    );
}

#[test]
fn shell_join_quotes_what_a_shell_would_otherwise_split() {
    assert_eq!(
        shell_join(Path::new("/usr/bin/heph"), &["a".to_string()]),
        "/usr/bin/heph a"
    );
    assert_eq!(
        shell_join(
            Path::new("/Applications/My Tools/heph"),
            &["//auth:cloud".to_string()]
        ),
        "'/Applications/My Tools/heph' //auth:cloud"
    );
}

/// A netrc presentation claims each machine in lower case. The claim holds the
/// clash sentence that the host puts after "declares both A and B, and".
#[test]
fn netrc_check_claims_each_machine_by_its_lowercased_name() {
    let req = hplugin::credential::CheckRequest {
        credential: "//auth:a".to_string(),
        config: serde_json::json!({
            "machines": ["A.example", "b.example"],
            "login": "${netrc:u}",
            "password": "${netrc:p}",
        }),
        env: BTreeMap::new(),
        files: BTreeMap::new(),
    };
    let claims = Netrc.check(&req).expect("check");
    let keys: Vec<&str> = claims.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["a.example", "b.example"]);
    assert_eq!(
        claims[0].clash,
        "both present the netrc machine `a.example` — a request carries one identity, so drop \
         `a.example` from one of them"
    );
    let env_claim = Netrc.declaration().env_claim.expect("an env claim");
    assert_eq!(env_claim.names, [NETRC_ENV]);
    assert!(env_claim.claim.is_none());
}
