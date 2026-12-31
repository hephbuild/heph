//! The claim rules, with the real declarations of the aws and gcp presenters:
//! what the credentials of one consumer, and the sources of one credential,
//! may not present together.
//!
//! The host compares claim keys and knows nothing of AWS. The aws plugin says
//! what it claims (a profile, or `[default]`), and that every source of one
//! credential must claim the same. It also says which variables claim
//! `[default]` when a presentation sets them itself. The gcp plugin claims the
//! one application default credential. Each refusal comes when the consumer's
//! def is resolved, before anything is acquired.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// A source that is never run here, yielding the aws kind's fields and a
/// `token`, presented as `present`.
fn source(present: &str) -> String {
    format!(
        r#"heph.auth.exec(["false"],
           fields = {{"access_key_id": "a", "secret_access_key": "s", "token": "t"}},
           present = {present})"#
    )
}

/// `//auth:<name>` for each credential, each source one presentation, and
/// `//app:use` holding every one of them.
fn workspace(creds: &[(&str, &[&str])]) -> Workspace {
    let ws = Workspace::new();
    let mut auth = String::new();
    for (name, presentations) in creds {
        let sources: Vec<String> = presentations.iter().map(|p| source(p)).collect();
        auth.push_str(&format!(
            "\ntarget(name = \"{name}\", driver = \"auth.credential\",\n       sources = [{}])\n",
            sources.join(", ")
        ));
    }
    ws.write_build_file("auth", &auth);
    let held: Vec<String> = creds
        .iter()
        .map(|(name, _)| format!("\"//auth:{name}\""))
        .collect();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = [{}], run = ["true > o.txt"])
"#,
            held.join(", ")
        ),
    );
    ws
}

/// `//app:use`'s def, or why it is refused.
async fn def(ws: &Workspace) -> anyhow::Result<()> {
    Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr("//app:use")?)
        .await
        .map(drop)
}

/// The refusal of `//app:use`'s def, as text.
async fn refused(creds: &[(&str, &[&str])]) -> anyhow::Result<String> {
    let ws = workspace(creds);
    match def(&ws).await {
        Ok(()) => anyhow::bail!("//app:use must be refused: {creds:?}"),
        Err(e) => Ok(format!("{e:#}")),
    }
}

const DEFAULT: &str = "heph.aws.process()";
const ECR: &str = r#"heph.aws.process(profile = "ecr")"#;
const SHARED: &str = r#"heph.aws.process(profile = "shared")"#;
const X_AND_DEFAULT: &str = r#"heph.aws.process(profile = "x", default = True)"#;
const ENV_ROLE: &str = r#"{"env": {"AWS_ROLE_ARN": "${token}"}}"#;
const ENV_ROLE_AND_HELPER: &str =
    r#"{"env": {"AWS_ROLE_ARN": "${token}"}, "helper": {"presenter": "aws", "profile": "ecr"}}"#;
const ENV_KEYS: &str = r#"{"env": {"AWS_ACCESS_KEY_ID": "${token}"}}"#;
const ENV_OTHER: &str = r#"{"env": {"GH_TOKEN": "${token}"}}"#;

/// Two AWS credentials on one target are allowed as two profiles. As one
/// profile they are refused, and the refusal names the profile.
#[tokio::test]
async fn two_credentials_claiming_one_aws_profile_are_refused() -> anyhow::Result<()> {
    let ws = workspace(&[("ecr", &[ECR, ECR]), ("main", &[DEFAULT])]);
    def(&ws).await.expect("a profile and [default]");

    let err = refused(&[("a", &[SHARED, SHARED]), ("b", &[SHARED])]).await?;
    assert!(
        err.contains(
            "//app:use declares both //auth:a and //auth:b, and both present the AWS profile \
             `shared`"
        ),
        "{err}"
    );

    // `default = True` claims `[default]` beside its own name.
    let err = refused(&[("a", &[X_AND_DEFAULT]), ("b", &[DEFAULT])]).await?;
    assert!(err.contains("both present as `[default]`"), "{err}");
    Ok(())
}

/// An AWS identity in a presentation's `env` claims `[default]`. It may not
/// share a target with another AWS credential. SDKs read `AWS_ROLE_ARN` before
/// any profile, so `aws --profile ecr` beside it would assume its role.
#[tokio::test]
async fn an_aws_identity_in_the_environment_shares_a_target_with_no_aws_profile()
-> anyhow::Result<()> {
    for creds in [
        [("web", &[ENV_ROLE][..]), ("ecr", &[ECR][..])],
        [("ecr", &[ECR][..]), ("web", &[ENV_ROLE][..])],
    ] {
        let err = refused(&creds).await?;
        assert!(err.contains("//auth:web presents `AWS_ROLE_ARN`"), "{err}");
        assert!(err.contains("//auth:ecr"), "{err}");
        assert!(err.contains("`profile = …` on each"), "{err}");
    }

    // In one presentation beside a call through `aws`, the generic rule for one
    // presentation applies. Its words come from the aws declaration, not from
    // the auth code.
    let err = refused(&[("web", &[ENV_ROLE_AND_HELPER])]).await?;
    assert!(
        err.contains(
            "//auth:web presents `AWS_ROLE_ARN` in `env` beside `aws` in one presentation"
        ),
        "{err}"
    );

    // Beside a `[default]` callback, both are `[default]`.
    let err = refused(&[("keys", &[ENV_KEYS]), ("cb", &[DEFAULT])]).await?;
    assert!(err.contains("both present as `[default]`"), "{err}");

    // Beside a credential that is not AWS at all, nothing clashes.
    let ws = workspace(&[("web", &[ENV_ROLE]), ("gh", &[ENV_OTHER])]);
    def(&ws).await.expect("not an AWS credential");
    Ok(())
}

/// Every source of one credential must present the same AWS profiles. With a
/// laptop source as `ecr` and a CI source as `[default]`, the identity that a
/// target reaches would depend on which source heph used. A web identity in
/// `env` on CI and a `[default]` callback on a laptop are the same claim.
#[tokio::test]
async fn every_source_of_a_credential_presents_the_same_aws_profiles() -> anyhow::Result<()> {
    let err = refused(&[("c", &[ECR, DEFAULT])]).await?;
    assert!(
        err.contains("claims `ecr` of `aws` and sources[1]"),
        "{err}"
    );
    assert!(
        err.contains("Every source of one credential makes the same claims of `aws`"),
        "{err}"
    );

    let ws = workspace(&[("c", &[ENV_ROLE, DEFAULT])]);
    def(&ws).await.expect("both `[default]`");
    Ok(())
}

const GCP_A: &str = r#"{"helper": {"presenter": "gcp", "audience": "a"}}"#;
const GCP_B: &str = r#"{"helper": {"presenter": "gcp", "audience": "b"}}"#;
const GCP_TEMPLATE: &str =
    r#"{"files": {"adc": "${token}"}, "env": {"GOOGLE_APPLICATION_CREDENTIALS": "${file:adc}"}}"#;

/// A process has one Google application default credential (ADC), so two
/// credentials on one target may not both present it. heph refuses them when it
/// resolves the def, and names both. A refusal at the start of the run would
/// name neither.
///
/// The cases are two `gcp` helpers, whatever their audiences, and a template
/// that names the ADC document beside a helper. The generic rule covers two
/// templates that set one variable.
#[tokio::test]
async fn two_gcp_credentials_on_one_target_are_refused_naming_both() -> anyhow::Result<()> {
    for creds in [
        [("a", &[GCP_A][..]), ("b", &[GCP_B][..])],
        [("a", &[GCP_TEMPLATE][..]), ("b", &[GCP_A][..])],
        [("a", &[GCP_A][..]), ("b", &[GCP_TEMPLATE][..])],
    ] {
        let err = refused(&creds).await?;
        assert!(
            err.contains(
                "//app:use declares both //auth:a and //auth:b, and both present the Google \
                 application default credential"
            ),
            "{creds:?}: {err}"
        );
    }

    // One credential may present it in two ways (a laptop source and a CI
    // source), and a gcp credential may be beside an aws one.
    let ws = workspace(&[("g", &[GCP_A, GCP_TEMPLATE]), ("ecr", &[ECR])]);
    def(&ws).await.expect("one ADC");
    Ok(())
}
