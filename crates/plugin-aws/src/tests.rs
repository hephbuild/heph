use super::*;
use hplugin::credential::kit::testing::PresenterNow as CredentialPresenter;
use hplugin::credential::kit::testing::{self, json, material, present_req, respond};
use hplugin::credential::{MergePart, Reservations, check_merged};
use std::path::PathBuf;

/// The settings the declaration types for a BUILD file are exactly the ones
/// the presenter decodes, each with the type it decodes.
#[test]
fn aws_declares_exactly_the_helper_settings_it_decodes() {
    testing::assert_helper_fields_decode::<AwsConfig>(&Aws.declaration().helper_fields);
}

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
    let decl = Aws.declaration();
    let res = Reservations::of([(PLUGIN, &decl)]).expect("reservations");
    check_merged(PLUGIN, &decl, &res, &merged).expect("declared");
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
fn aws_merge_of_one_credential_makes_it_the_default() {
    let parts = vec![aws_part(
        "//auth:ecr",
        serde_json::json!({"profile": "ecr"}),
    )];
    let merged = Aws.merge(&merge_req(parts)).expect("merge");
    let decl = Aws.declaration();
    let res = Reservations::of([(PLUGIN, &decl)]).expect("reservations");
    check_merged(PLUGIN, &decl, &res, &merged).expect("declared");
    assert_eq!(
        String::from_utf8(merged.files[AWS_CONFIG_NAME].clone()).expect("utf-8"),
        "# //auth:ecr\n[default]\ncredential_process = /usr/local/bin/heph __auth-helper x\n\
         # //auth:ecr\n[profile ecr]\ncredential_process = /usr/local/bin/heph __auth-helper x\n"
    );
    assert_eq!(merged.env["AWS_PROFILE"], "default");

    // `default = True` on the one credential says what it already is.
    let parts = vec![aws_part(
        "//auth:ecr",
        serde_json::json!({"profile": "ecr", "default": true}),
    )];
    let explicit = Aws.merge(&merge_req(parts)).expect("merge");
    assert_eq!(explicit, merged);
}

#[test]
fn aws_merge_of_several_without_a_default_selects_no_ambient_profile() {
    let parts = vec![
        aws_part("//auth:ecr", serde_json::json!({"profile": "ecr"})),
        aws_part("//auth:s3", serde_json::json!({"profile": "s3"})),
    ];
    let merged = Aws.merge(&merge_req(parts)).expect("merge");
    assert_eq!(merged.env["AWS_PROFILE"], AWS_NO_DEFAULT_PROFILE);
    let doc = String::from_utf8(merged.files[AWS_CONFIG_NAME].clone()).expect("utf-8");
    assert!(!doc.contains("[default]"), "{doc}");
    validate_profile_name(AWS_NO_DEFAULT_PROFILE)
        .expect_err("the placeholder is a name no profile can have");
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

#[test]
fn an_aws_config_value_cannot_end_its_line() {
    ini_line("role_arn", "arn:aws:iam::1:role/r").expect("an ARN");
    for bad in ["a\nb", "a\rb", "arn\n[profile evil]"] {
        ini_line("role_arn", bad).expect_err(bad);
    }
}

/// The host refuses a presenter that does not keep to its declaration. It
/// checks the declaration itself, and what a render writes.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let m = material(&[("token", "t")], None);
    // The presenter `aws` has the plugin's own name, and `aws.s3` has a local
    // name.
    let configs = [
        (
            PLUGIN,
            serde_json::json!({"profile": "ecr", "default": true}),
        ),
        ("s3", serde_json::json!({"region": "eu-west-1"})),
    ];
    assert_eq!(presenters().len(), configs.len());
    for (p, (name, cfg)) in presenters().into_iter().zip(configs) {
        assert_eq!(p.name(), name);
        let decl = p.declaration();
        let res = Reservations::of([(PLUGIN, &decl)]).expect("reservations");
        hplugin::credential::check_declaration(PLUGIN, &decl, &res).expect("declaration");
        assert!(decl.responds);
        let req = present_req("//auth:c", cfg, &m);
        let rendered = hcore::blocking::block_on(p.present(&req)).expect("present");
        hplugin::credential::check_rendered(PLUGIN, &decl, &res, &rendered).expect("in bounds");
    }
}

/// The `aws` kind is this plugin's: a key pair, and a session token when the
/// credentials are temporary. Material holding the pair is of it.
#[test]
fn the_aws_kind_is_declared_here() {
    let decl = Aws.declaration();
    let res = Reservations::of([(PLUGIN, &decl)]).expect("reservations");
    let kind = res
        .kinds()
        .iter()
        .find(|k| k.name == AWS_KIND)
        .expect("the aws kind");
    assert_eq!(kind.fields, ["access_key_id", "secret_access_key"]);
    assert_eq!(kind.optional, ["session_token"]);
    let fields = ["access_key_id", "secret_access_key", "session_token"]
        .map(str::to_string)
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        MaterialKindDecl::infer(&fields, res.kinds()),
        Some(AWS_KIND)
    );
}

/// The region variables select content. With the aws presenter registered, no
/// presenter may declare one, in upper or lower case.
#[test]
fn the_region_variables_are_content_selectors() {
    let aws = Aws.declaration();
    for sel in AWS_CONTENT_SELECTORS {
        let lower = sel.to_ascii_lowercase();
        let other = PresenterDecl {
            env: hplugin::credential::kit::exact(&[lower.as_str()]),
            ..PresenterDecl::default()
        };
        let res = Reservations::of([(PLUGIN, &aws), ("x.other", &other)]).expect("reservations");
        let err = hplugin::credential::check_declaration("x.other", &other, &res)
            .expect_err("a content selector");
        assert!(
            format!("{err:#}").contains("selects content"),
            "{sel}: {err:#}"
        );
    }
}

/// The AWS config sections a presentation claims: its `profile`, or
/// `[default]` without one, plus `[default]` with `default = True`. Each
/// claim's clash sentence says which section two credentials both present.
#[test]
fn a_presentation_claims_its_profile_or_default() {
    let keys = |cfg: serde_json::Value| -> Vec<String> {
        testing::check(&Aws, cfg, &[], &[])
            .expect("check")
            .into_iter()
            .map(|c| c.key)
            .collect()
    };
    assert_eq!(keys(serde_json::json!({})), ["default"]);
    assert_eq!(keys(serde_json::json!({"profile": "ecr"})), ["ecr"]);
    assert_eq!(
        keys(serde_json::json!({"profile": "ecr", "default": true})),
        ["ecr", "default"]
    );

    let claims =
        testing::check(&Aws, serde_json::json!({"profile": "ecr"}), &[], &[]).expect("check");
    assert!(
        claims[0]
            .clash
            .contains("both present the AWS profile `ecr`"),
        "{:?}",
        claims[0]
    );
    let claims = testing::check(&Aws, serde_json::json!({}), &[], &[]).expect("check");
    assert!(
        claims[0].clash.contains("both present as `[default]`"),
        "{:?}",
        claims[0]
    );

    // An identity in a presentation's `env` claims `[default]` too: SDKs
    // read the variables before any profile.
    let ec = Aws.declaration().env_claim.expect("an env claim");
    assert_eq!(ec.names, AWS_IDENTITY_ENV);
    assert_eq!(
        ec.claim.map(|c| c.key).as_deref(),
        Some(AWS_DEFAULT_PROFILE)
    );
    assert!(ec.why.contains("`profile = …` on each"), "{}", ec.why);
    assert!(Aws.declaration().uniform_claims);
}

/// The declaration's fields, checked against each other at parse.
#[test]
fn the_check_holds_the_fields_to_each_other() {
    let token = [("token", "${id_token}")];
    // `true`: with the presented token file.
    let cases: &[(&str, serde_json::Value, bool, &str)] = &[
        (
            "default without a profile",
            serde_json::json!({"default": true}),
            true,
            "needs a `profile`",
        ),
        (
            "session name without a role",
            serde_json::json!({"session_name": "ci"}),
            true,
            "needs a `role`",
        ),
        (
            "role without a token file",
            serde_json::json!({"role": "arn:aws:iam::1:role/r"}),
            false,
            "presented file `token`",
        ),
        (
            "the name `default`",
            serde_json::json!({"profile": "default"}),
            false,
            "leave `profile` out",
        ),
        (
            "a name that closes the header",
            serde_json::json!({"profile": "a]\n[evil"}),
            false,
            "section header",
        ),
        (
            "an empty name",
            serde_json::json!({"profile": ""}),
            false,
            "non-empty",
        ),
        (
            "a name with a space",
            serde_json::json!({"profile": "my profile"}),
            false,
            "section header",
        ),
        (
            "a non-ASCII name",
            serde_json::json!({"profile": "prød"}),
            false,
            "section header",
        ),
    ];
    for (what, cfg, with_token, want) in cases {
        let files: &[(&str, &str)] = if *with_token { &token } else { &[] };
        let err = testing::check(&Aws, cfg.clone(), &[], files).expect_err(what);
        assert!(format!("{err:#}").contains(want), "{what}: {err:#}");
    }

    // The web-identity form passes with its token file; its role is a
    // template, which the check leaves to the render.
    let claims = testing::check(
        &Aws,
        serde_json::json!({
            "profile": "ecr",
            "role": "${read://infra:role-arn}",
            "session_name": "ci",
        }),
        &[],
        &token,
    )
    .expect("web identity");
    assert_eq!(claims.len(), 1);
}

/// A web-identity session name is checked against what STS accepts, where it
/// was written rather than by `AssumeRoleWithWebIdentity` inside a target.
#[test]
fn a_session_name_is_checked_against_what_sts_accepts() {
    let with_session = |name: &str| {
        testing::check(
            &Aws,
            serde_json::json!({"role": "arn:aws:iam::1:role/r", "session_name": name}),
            &[],
            &[("token", "${id_token}")],
        )
    };
    let too_long = "a".repeat(65);
    for bad in ["", "a", too_long.as_str(), "my session", "ci/main", "prød"] {
        let err = with_session(bad).expect_err(bad);
        assert!(
            format!("{err:#}").contains("`session_name`"),
            "{bad:?}: {err:#}"
        );
    }
    let longest = "a".repeat(64);
    for good in [
        "ci",
        "heph",
        "a_b+c=d,e.f@g-h",
        "GitHub-Run.42",
        longest.as_str(),
    ] {
        with_session(good).expect(good);
    }
}

/// The check refuses an unknown key, a deferred value outside `role`, and a
/// misspelled template kind in `role`. The last is caught at the same point as
/// one in an `env` template. A deferred `role` is a template like any other
/// and passes.
#[test]
fn the_check_refuses_an_unknown_key_a_stray_deferred_value_and_a_bad_role() {
    let token = [(AWS_WEB_IDENTITY_TOKEN_FILE, "${id_token}")];
    let check = |cfg: serde_json::Value| testing::check(&Aws, cfg, &[], &token);

    check(serde_json::json!({"role": "${read://infra:role-arn}"})).expect("a deferred role");

    let err = check(serde_json::json!({"hosts": ["x"]})).expect_err("unknown key");
    let msg = format!("{err:#}");
    assert!(msg.contains("aws") && msg.contains("hosts"), "{msg}");

    let err = check(serde_json::json!({"profile": "${read://infra:profile}"}))
        .expect_err("deferred profile");
    assert!(format!("{err:#}").contains("`profile`"), "{err:#}");

    let err = check(serde_json::json!({"role": "${fiel:token}"})).expect_err("unknown kind");
    assert!(format!("{err:#}").contains("helper.role"), "{err:#}");
}
