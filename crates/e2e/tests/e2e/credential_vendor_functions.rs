//! The vendor plugins' BUILD functions (D3), end to end: `heph.aws.*` and
//! `heph.gcp.*` declare an `exec` source over a tool target, and a consumer
//! receives what that tool printed. Each fake CLI is a tool target named as
//! the real one (`aws`, `gcloud`) and refuses any argv but the one the
//! function documents, so a run that succeeds ran exactly that command.
//!
//! The harness registers the functions through the stable ABI and back
//! (`common::PRESENTER_PLUGINS`), as a cdylib hands them to the host.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use heph::engine::{OutputMatcher, ResultOptions};
use std::sync::Arc;
use std::time::Duration;

/// A bound on every run here.
const BOUND: Duration = Duration::from_secs(120);

/// `//tools:<name>`, a bash target whose output `<name>` is a script that
/// fails unless its arguments are `argv`, and otherwise prints `stdout`.
fn write_fake_cli(ws: &Workspace, name: &str, argv: &str, stdout: &str) {
    ws.write_file(
        &format!("tools/{name}.sh"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$*\" != '{argv}' ]; then echo \"unexpected argv: $*\" >&2; exit 3; fi\n\
             printf '%s' '{stdout}'\n"
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "{name}", driver = "bash", out = "{name}",
       deps = {{"s": "//@heph/fs:file@f=tools/{name}.sh"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#
        ),
    );
}

/// `//auth:c`, whose one source is `source`; and `//app:a`, an uncached
/// consumer writing `print` (a shell word over the presented env, its quotes
/// escaped for the BUILD string) to its output.
fn write_credential(ws: &Workspace, source: &str, print: &str) {
    ws.write_build_file(
        "auth",
        &format!(r#"target(name = "c", driver = "auth.credential", sources = [{source}])"#),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = ["printf '%s' {print} > o.txt"])"#
        ),
    );
}

/// `//app:a`'s output, under [`BOUND`].
async fn consumer_output(ws: &Workspace) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let r = tokio::time::timeout(
        BOUND,
        Arc::clone(&ws.engine).result_addr(
            ws.engine.new_state(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the run hung")??;
    Ok(common::artifact_string(&r))
}

/// `heph.aws.sso_profile` runs `aws configure export-credentials` from the
/// tool and maps the process-credential JSON onto kind `aws`.
#[tokio::test]
async fn sso_profile_acquires_through_the_aws_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "aws",
        "configure export-credentials --profile main --format process",
        r#"{"Version":1,"AccessKeyId":"AKIAFAKE","SecretAccessKey":"sk","SessionToken":"st","Expiration":"2099-01-01T00:00:00Z"}"#,
    );
    write_credential(
        &ws,
        r#"heph.aws.sso_profile(profile = "main", tool = "//tools:aws",
              present = {"env": {"K": "${access_key_id}", "S": "${session_token}"}})"#,
        r#"\"$K:$S\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "AKIAFAKE:st");
    Ok(())
}

/// `heph.aws.ecr_login` passes the registry's region, and the CLI's raw
/// output is the password beside the literal username `AWS`.
#[tokio::test]
async fn ecr_login_yields_aws_and_the_password() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "aws",
        "ecr get-login-password --region eu-west-1",
        "ecr-password",
    );
    write_credential(
        &ws,
        r#"heph.aws.ecr_login(tool = "//tools:aws",
              registry = "111111111111.dkr.ecr.eu-west-1.amazonaws.com",
              present = {"env": {"U": "${username}", "P": "${password}"}})"#,
        r#"\"$U:$P\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "AWS:ecr-password");
    Ok(())
}

/// `heph.gcp.access_token` reads `config-helper`'s JSON: the token as
/// `bearer`, and the expiry gcloud reports rather than the fallback ttl.
#[tokio::test]
async fn gcp_access_token_reads_the_token_and_its_reported_expiry() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "gcloud",
        "config config-helper --format=json",
        r#"{"configuration":{"active_configuration":"default","properties":{"core":{"project":"p"}}},"credential":{"access_token":"ya29.fake","id_token":"idt","token_expiry":"2099-01-01T00:00:00Z"},"sentinels":{"config_sentinel":"/x/config_sentinel"}}"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tool = "//tools:gcloud",
              present = {"env": {"T": "${token}"}})"#,
        r#"\"$T\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.fake");

    let m = tokio::time::timeout(
        BOUND,
        ws.engine.refresh_credential_source(
            &ws.engine.new_state(),
            &heph::htaddr::parse_addr("//auth:c")?,
            0,
            &heph::engine::credential::Chain::root(),
        ),
    )
    .await
    .context("the refresh hung")??;
    assert_eq!(m.fields.get("token").map(String::as_str), Some("ya29.fake"));
    // 2099-01-01T00:00:00Z: the reported end, not now + 45m.
    assert_eq!(m.expires_at, Some(4_070_908_800));
    Ok(())
}

/// `heph.gcp.token_env()` presents the access token as a file named by
/// `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` and as `GOOGLE_OAUTH_ACCESS_TOKEN`, both
/// the token `heph.gcp.access_token` acquired.
#[tokio::test]
async fn gcp_token_env_presents_the_token_file_and_the_variable() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "gcloud",
        "config config-helper --format=json",
        r#"{"credential":{"access_token":"ya29.fake","token_expiry":"2099-01-01T00:00:00Z"}}"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tool = "//tools:gcloud", present = heph.gcp.token_env())"#,
        r#"\"$(cat \"$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE\"):$GOOGLE_OAUTH_ACCESS_TOKEN\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.fake:ya29.fake");
    Ok(())
}

/// D3: a vendor function exists only once its plugin is configured, and the
/// refusal says where the entry goes.
#[tokio::test]
async fn a_vendor_function_without_its_plugin_names_the_entry_to_add() -> anyhow::Result<()> {
    // The buildfile provider and auth only: no aws plugin.
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginexec::Driver::new_bash()))
        .build()?;
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.aws.sso_profile(profile = "main", tool = "//tools:aws")])"#,
    );
    let err = ws
        .get_spec("//auth:c")
        .await
        .err()
        .context("heph.aws without the aws plugin must be refused")?;
    let msg = format!("{err:#}");
    for want in [
        "heph.aws.sso_profile: no plugin named \"aws\"",
        "add its entry to `plugins:` in `.hephconfig`",
    ] {
        assert!(msg.contains(want), "{want:?} in {msg}");
    }
    Ok(())
}
