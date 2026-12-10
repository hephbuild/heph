use super::*;
use hplugin::credential::{
    MergePart, check_declaration, check_merged, check_rendered, read_request,
};

fn material(pairs: &[(&str, &str)], expires_at: Option<u64>) -> Material {
    Material {
        fields: pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        files: BTreeMap::new(),
        expires_at,
    }
}

fn json(b: &[u8]) -> serde_json::Value {
    serde_json::from_slice(b).expect("valid json")
}

fn respond(
    p: &dyn CredentialPresenter,
    m: &Material,
    stdin: &str,
    config: Option<serde_json::Value>,
) -> anyhow::Result<Vec<u8>> {
    p.respond(&RespondRequest {
        operation: Some("get".to_string()),
        stdin: stdin.to_string(),
        material: m.clone(),
        config,
    })
}

fn text(b: anyhow::Result<Vec<u8>>) -> String {
    String::from_utf8(b.expect("respond")).expect("utf-8")
}

fn call() -> HelperCall {
    HelperCall {
        command: PathBuf::from("/usr/local/bin/heph"),
        args: vec!["__auth-helper".to_string(), "x".to_string()],
    }
}

fn present_req(credential: &str, config: serde_json::Value, m: &Material) -> PresentRequest {
    PresentRequest {
        credential: credential.to_string(),
        package: "auth".to_string(),
        material: m.clone(),
        config,
        deferred: BTreeMap::new(),
        dir: PathBuf::from("/s/.heph/auth/c"),
        files: BTreeMap::new(),
        helper: Some(call()),
    }
}

// ---------------------------------------------------------------------------
// The helper conformance tests, moved from `src/commands/auth_helper.rs`.
// ---------------------------------------------------------------------------

/// AWS rejects anything but `Version: 1`, and re-invokes against
/// `Expiration`.
#[test]
fn aws_speaks_the_credential_process_contract() {
    let m = material(
        &[
            ("access_key_id", "AKIA"),
            ("secret_access_key", "sec"),
            ("session_token", "tok"),
        ],
        Some(1_893_456_000),
    );
    let doc = json(&respond(&Aws, &m, "", None).expect("render"));
    assert_eq!(doc["Version"], 1);
    assert_eq!(doc["AccessKeyId"], "AKIA");
    assert_eq!(doc["SecretAccessKey"], "sec");
    assert_eq!(doc["SessionToken"], "tok");
    assert_eq!(doc["Expiration"], "2030-01-01T00:00:00+00:00");
}

#[test]
fn aws_accepts_either_spelling_of_a_field() {
    // The AWS CLI prints `AccessKeyId`; an author's own `fields` map is more
    // likely to say `access_key_id`. Both must work.
    let m = material(&[("AccessKeyId", "A"), ("SecretAccessKey", "S")], None);
    let doc = json(&respond(&Aws, &m, "", None).expect("render"));
    assert_eq!(doc["AccessKeyId"], "A");
    // No session token and no expiry: a long-lived key pair is a legal
    // credential-process answer, and inventing an `Expiration` would make the
    // SDK re-invoke forever.
    assert!(doc.get("SessionToken").is_none());
    assert!(doc.get("Expiration").is_none());
}

#[test]
fn aws_names_what_is_missing_rather_than_emitting_a_half_document() {
    let err = respond(&Aws, &material(&[("token", "t")], None), "", None).expect_err("must fail");
    let msg = format!("{err:#}");
    assert!(msg.contains("access key id"), "{msg}");
    assert!(
        msg.contains("token"),
        "must name what the source did yield: {msg}"
    );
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

#[test]
fn docker_answers_the_registry_it_was_asked_about() {
    let out = respond(
        &Docker,
        &material(&[("token", "t")], None),
        "ghcr.io\n",
        None,
    );
    let doc = json(&out.expect("render"));
    assert_eq!(doc["ServerURL"], "ghcr.io");
    assert_eq!(doc["Secret"], "t");
    // The identity-token convention: a registry accepts a bearer token
    // through a username/password protocol only under this literal username.
    assert_eq!(doc["Username"], "<token>");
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

// ---------------------------------------------------------------------------
// T-P: request matching.
// ---------------------------------------------------------------------------

fn docker_cfg(registries: &[&str]) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "dialect": "Docker", "registries": registries }))
}

fn git_cfg(hosts: &[&str]) -> Option<serde_json::Value> {
    Some(serde_json::json!({ "dialect": "Git", "hosts": hosts }))
}

fn is_unmatched(r: &anyhow::Result<Vec<u8>>) -> bool {
    matches!(r, Err(e) if e.downcast_ref::<UnmatchedRequest>().is_some())
}

#[test]
fn printer_matches_requests() {
    let m = material(&[("token", "t")], None);
    let docker = |stdin: &str, declared: &[&str]| respond(&Docker, &m, stdin, docker_cfg(declared));
    let git = |stdin: &str, declared: &[&str]| respond(&Git, &m, stdin, git_cfg(declared));

    // docker: equal to a declared registry; the ServerURL is what was asked.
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
        for p in [&Docker as &dyn CredentialPresenter, &Git] {
            let out = p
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

    let err = respond(
        &Git,
        &m,
        "protocol=https\nhost=gitlab.com\n\n",
        git_cfg(&["github.com"]),
    )
    .expect_err("miss");
    let msg = format!("{err:#}");
    assert!(err.downcast_ref::<UnmatchedRequest>().is_some(), "{msg}");
    assert!(msg.contains("https://gitlab.com"), "{msg}");
    assert!(msg.contains("github.com"), "{msg}");
}

// ---------------------------------------------------------------------------
// Declarations and renders against the host's rules.
// ---------------------------------------------------------------------------

#[test]
fn every_builtin_declaration_passes_the_host_check() {
    let ps = presenters();
    assert_eq!(ps.len(), 7);
    for p in &ps {
        let component = format!("{AUTH_PLUGIN}.{}", p.name());
        check_declaration(&component, &p.declaration()).unwrap_or_else(|e| {
            panic!("{component}: {e:#}");
        });
    }
    for d in Dialect::ALL {
        let p = presenter(d.as_str()).expect("a presenter per dialect");
        assert_eq!(format!("{AUTH_PLUGIN}.{}", p.name()), dialect_component(d));
        assert!(p.declaration().responds, "{}", d.as_str());
    }
}

#[test]
fn every_helper_render_stays_inside_its_declaration() {
    let m = material(&[("token", "t"), ("id_token", "j")], None);
    let cfg = serde_json::json!({
        "registries": ["ghcr.io"],
        "hosts": ["github.com", "gitlab.com"],
        "audience": "aud",
        "impersonate": "sa@p.iam.gserviceaccount.com",
        "profile": "ecr",
        "default": true,
    });
    for p in presenters() {
        if p.name() == "template" || p.name() == "netrc" {
            continue;
        }
        let component = format!("{AUTH_PLUGIN}.{}", p.name());
        let rendered = p
            .present(&present_req("//auth:c", cfg.clone(), &m))
            .expect("present");
        check_rendered(&component, &p.declaration(), &rendered)
            .unwrap_or_else(|e| panic!("{component}: {e:#}"));
    }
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

#[test]
fn docker_presents_a_cred_helpers_config_and_its_shim() {
    let m = material(&[("token", "t")], None);
    let r = Docker
        .present(&present_req(
            "//auth:reg",
            serde_json::json!({"registries": ["ghcr.io"]}),
            &m,
        ))
        .expect("present");
    assert_eq!(
        r.files["config.json"],
        br#"{"credHelpers":{"ghcr.io":"heph"}}"#
    );
    assert_eq!(r.env["DOCKER_CONFIG"], "/s/.heph/auth/c/docker");
    assert_eq!(r.shims, [DOCKER_SHIM]);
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
    check_rendered(TEMPLATE_COMPONENT, &Template.declaration(), &r).expect("in bounds");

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
// Merges.
// ---------------------------------------------------------------------------

fn aws_part(credential: &str, cfg: serde_json::Value) -> MergePart {
    let m = material(&[], None);
    let r = Aws
        .present(&present_req(credential, cfg, &m))
        .expect("present");
    MergePart {
        credential: credential.to_string(),
        sections: r.sections,
    }
}

fn merge_req(parts: Vec<MergePart>) -> MergeRequest {
    MergeRequest {
        dir: PathBuf::from("/s/.heph/auth"),
        parts,
    }
}

#[test]
fn aws_merge_writes_one_config_with_default_first() {
    let parts = vec![
        aws_part("//auth:ecr", serde_json::json!({"profile": "ecr"})),
        aws_part("//auth:main", serde_json::json!({})),
    ];
    let merged = Aws.merge(&merge_req(parts)).expect("merge");
    check_merged("auth.aws", &Aws.declaration(), &merged).expect("declared");
    assert_eq!(
        String::from_utf8(merged.files[AWS_CONFIG_NAME].clone()).expect("utf-8"),
        "# //auth:main\n[default]\ncredential_process = /usr/local/bin/heph __auth-helper x\n\
         # //auth:ecr\n[profile ecr]\ncredential_process = /usr/local/bin/heph __auth-helper x\n"
    );
    assert!(merged.files[AWS_CREDENTIALS_NAME].is_empty());
    assert_eq!(merged.env["AWS_CONFIG_FILE"], "/s/.heph/auth/aws-config");
    assert_eq!(
        merged.env["AWS_SHARED_CREDENTIALS_FILE"],
        "/s/.heph/auth/aws-credentials"
    );
    assert_eq!(merged.env["AWS_PROFILE"], "default");
}

#[test]
fn aws_merge_without_a_default_selects_no_ambient_profile() {
    let parts = vec![aws_part(
        "//auth:ecr",
        serde_json::json!({"profile": "ecr"}),
    )];
    let merged = Aws.merge(&merge_req(parts)).expect("merge");
    assert_eq!(merged.env["AWS_PROFILE"], AWS_NO_DEFAULT_PROFILE);
}

#[test]
fn aws_merge_refuses_one_profile_claimed_twice() {
    let parts = vec![
        aws_part("//auth:a", serde_json::json!({"profile": "ecr"})),
        aws_part(
            "//auth:b",
            serde_json::json!({"profile": "x", "default": true}),
        ),
        aws_part("//auth:c", serde_json::json!({"profile": "ecr"})),
    ];
    let err = Aws.merge(&merge_req(parts)).expect_err("clash");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("//auth:a and //auth:c both present the AWS profile `ecr`"),
        "{msg}"
    );

    let parts = vec![
        aws_part("//auth:a", serde_json::json!({})),
        aws_part(
            "//auth:b",
            serde_json::json!({"profile": "x", "default": true}),
        ),
    ];
    let msg = format!("{:#}", Aws.merge(&merge_req(parts)).expect_err("clash"));
    assert!(
        msg.contains("//auth:a and //auth:b both present as `[default]`"),
        "{msg}"
    );
}

#[test]
fn aws_web_identity_renders_role_and_token_file() {
    let m = material(&[], None);
    let mut req = present_req(
        "//auth:ci",
        serde_json::json!({"role": "arn:aws:iam::1:role/ci", "session_name": "ci"}),
        &m,
    );
    req.files
        .insert("token".to_string(), PathBuf::from("/s/.heph/auth/c/token"));
    let r = Aws.present(&req).expect("present");
    assert_eq!(
        r.sections,
        [ConfigSection {
            claims: vec!["default".to_string()],
            entries: vec![
                ("role_arn".to_string(), "arn:aws:iam::1:role/ci".to_string()),
                (
                    "web_identity_token_file".to_string(),
                    "/s/.heph/auth/c/token".to_string()
                ),
                ("role_session_name".to_string(), "ci".to_string()),
            ],
        }]
    );
    req.files.clear();
    let msg = format!("{:#}", Aws.present(&req).expect_err("no token"));
    assert!(msg.contains("presented file `token`"), "{msg}");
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
    check_rendered("auth.netrc", &Netrc.declaration(), &r).expect("declared");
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
    check_merged("auth.netrc", &Netrc.declaration(), &merged).expect("declared");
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

#[test]
fn an_aws_config_value_cannot_end_its_line() {
    ini_line("role_arn", "arn:aws:iam::1:role/r").expect("an ARN");
    for bad in ["a\nb", "a\rb", "arn\n[profile evil]"] {
        ini_line("role_arn", bad).expect_err(bad);
    }
}
