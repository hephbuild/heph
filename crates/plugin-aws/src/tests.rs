use super::*;
use hplugin::credential::kit::testing::{json, material, present_req, respond};
use hplugin::credential::{MergePart, check_merged};
use std::path::PathBuf;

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
    check_merged(PLUGIN, &Aws.declaration(), &merged).expect("declared");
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

#[test]
fn an_aws_config_value_cannot_end_its_line() {
    ini_line("role_arn", "arn:aws:iam::1:role/r").expect("an ARN");
    for bad in ["a\nb", "a\rb", "arn\n[profile evil]"] {
        ini_line("role_arn", bad).expect_err(bad);
    }
}

/// The host holds the presenter to its declaration (D20): the declaration
/// itself, and what a render writes.
#[test]
fn the_declaration_and_a_render_pass_the_host_check() {
    let cfg = serde_json::json!({"profile": "ecr", "default": true});
    let m = material(&[("token", "t")], None);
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
