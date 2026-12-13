use super::*;
use hplugin::credential::kit::testing::{call, material, present_req, respond, text};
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

// ---------------------------------------------------------------------------
// The helper conformance tests, moved from `src/commands/auth_helper.rs`. The
// vendor formats' are in their plugins (aws, gcp, k8s, oci).
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// T-P: request matching. The docker half is `oci.docker`'s
// (`plugin-oci/src/pluginoci/credential_tests.rs`).
// ---------------------------------------------------------------------------

fn git_cfg(hosts: &[&str]) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "dialect": "Git", "hosts": hosts }))
}

fn is_unmatched(r: &anyhow::Result<Vec<u8>>) -> bool {
    matches!(r, Err(e) if e.downcast_ref::<UnmatchedRequest>().is_some())
}

#[test]
fn printer_matches_requests() {
    let m = material(&[("token", "t")], None);
    let git = |stdin: &str, declared: &[&str]| respond(&Git, &m, stdin, git_cfg(declared));

    // git: https and a declared host; unknown keys ignored.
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

    // The request body is bounded by the host: exactly 64 KiB is accepted,
    // one byte over or not UTF-8 is refused, saying which.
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

// ---------------------------------------------------------------------------
// Declarations and renders against the host's rules.
// ---------------------------------------------------------------------------

#[test]
fn every_builtin_declaration_passes_the_host_check() {
    let ps = presenters();
    let names: Vec<_> = ps.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["template", "netrc", "git"]);
    let res = res();
    for p in &ps {
        let component = format!("{AUTH_PLUGIN}.{}", p.name());
        check_declaration(&component, &p.declaration(), &res).unwrap_or_else(|e| {
            panic!("{component}: {e:#}");
        });
    }
}

/// D7: each dialect names the component of the plugin that owns its wire
/// format. Only git's is auth's own; the rest are vendor plugins', which a
/// workspace configures (the engine refuses a presentation whose plugin it
/// does not have, naming it).
#[test]
fn every_dialect_names_its_owning_plugins_component() {
    let mapped: Vec<_> = Dialect::ALL
        .into_iter()
        .map(|d| (d.as_str(), dialect_component(d)))
        .collect();
    assert_eq!(
        mapped,
        [
            ("aws", "aws"),
            ("gcp", "gcp"),
            ("docker", "oci.docker"),
            ("git", "auth.git"),
            ("kubernetes", "k8s.kubernetes"),
        ]
    );
    let git = presenter("git").expect("auth's own dialect");
    assert_eq!(
        format!("{AUTH_PLUGIN}.{}", git.name()),
        dialect_component(Dialect::Git)
    );
    assert!(git.declaration().responds);
    for d in Dialect::ALL.into_iter().filter(|d| *d != Dialect::Git) {
        assert!(presenter(d.as_str()).is_none(), "{} moved out", d.as_str());
    }
}

#[test]
fn every_helper_render_stays_inside_its_declaration() {
    let m = material(&[("token", "t")], None);
    let cfg = serde_json::json!({"hosts": ["github.com", "gitlab.com"]});
    let rendered = Git
        .present(&present_req("//auth:c", cfg, &m))
        .expect("present");
    check_rendered("auth.git", &Git.declaration(), &res(), &rendered).expect("declared");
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
    assert_eq!(r.env["GIT_CONFIG_COUNT"], "1");
    assert_eq!(
        r.env["GIT_CONFIG_KEY_0"],
        "credential.https://github.com.helper"
    );
    assert_eq!(
        r.env["GIT_CONFIG_VALUE_0"],
        "!/usr/local/bin/heph __auth-helper x"
    );
}

/// The shim a presenter's `shims` names (e.g. `oci.docker`'s) execs the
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
        "env": {"KUBECONFIG": "${file:a}"},
    });
    let r = Template
        .present(&present_req("//auth:k", cfg, &m))
        .expect("present");
    assert_eq!(r.files["b"], b"tok");
    assert_eq!(r.files["a"], b"/s/.heph/auth/c/b");
    assert_eq!(r.env["KUBECONFIG"], "/s/.heph/auth/c/a");
    // Templated: the host checks its names at render instead.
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
// Merges. The aws merge is the aws plugin's.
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
// The template renderer, moved from the engine.
// ---------------------------------------------------------------------------

#[test]
fn template_rendering_resolves_fields_files_and_the_helper_argv() {
    let material = material(&[("token", "tok")], None);
    let files = BTreeMap::from([("kc".to_string(), PathBuf::from("/s/.heph/auth/a/kc"))]);
    let helper = HelperCall {
        command: PathBuf::from("/usr/local/bin/heph"),
        args: vec!["__auth-helper".to_string(), "kubernetes".to_string()],
    };
    let deferred = BTreeMap::from([(
        "//infra:role-arn".to_string(),
        "arn:aws:iam::1:role/deployer".to_string(),
    )]);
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
    // A deferred value: config whose owner is the Terraform that created it,
    // resolved by the host before the presentation is rendered.
    assert_eq!(
        render("${read://infra:role-arn}", &ctx, &files).expect("render"),
        "arn:aws:iam::1:role/deployer"
    );
    assert_eq!(
        render("${file:kc}", &ctx, &files).expect("render"),
        "/s/.heph/auth/a/kc"
    );
    let err = render("${helper:command}", &ctx, &files).expect_err("no helper");
    assert!(err.downcast_ref::<UnknownPresentRef>().is_some(), "{err:#}");
    let with_dialect = RenderCtx {
        helper: Some(&helper),
        ..ctx
    };
    assert_eq!(
        render("${helper:command}", &with_dialect, &files).expect("render"),
        "/usr/local/bin/heph"
    );
    assert_eq!(
        render("${helper:args}", &with_dialect, &files).expect("render"),
        r#"["__auth-helper","kubernetes"]"#
    );
    // An unknown field names what the source did yield, rather than
    // substituting an empty string.
    let err = render("${nope}", &with_dialect, &files).expect_err("must fail");
    assert!(format!("{err:#}").contains("token"), "{err:#}");
}

/// 3d: `${netrc:<field>}` renders a field that is one netrc token, and
/// refuses one that is not, naming the field and never the value.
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
    // A bare `${field}` is unchanged: only the netrc kind holds the rule.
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
            &["//auth:aws".to_string()]
        ),
        "'/Applications/My Tools/heph' //auth:aws"
    );
}

/// A netrc presentation claims each machine, lowercased, with the clash
/// sentence the host puts after "declares both A and B, and".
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
