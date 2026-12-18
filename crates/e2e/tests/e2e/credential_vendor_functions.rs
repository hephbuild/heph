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
        r#"heph.aws.sso_profile(profile = "main", tools = "//tools:aws",
              present = {"env": {"K": "${access_key_id}", "S": "${session_token}"}})"#,
        r#"\"$K:$S\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "AKIAFAKE:st");
    Ok(())
}

/// `heph.aws.sso_profile`'s `env` reaches the command, `${workspace}`
/// substituted, and a second `tools` target is staged beside the first
/// without displacing the `aws` the command runs.
#[tokio::test]
async fn sso_profile_runs_with_its_env_beside_extra_tools() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file(
        "tools/aws.sh",
        "#!/bin/sh\n\
         if [ \"$*\" != 'configure export-credentials --profile dev --format process' ]; then\n\
         echo \"unexpected argv: $*\" >&2; exit 3; fi\n\
         printf '{\"Version\":1,\"AccessKeyId\":\"%s\",\"SecretAccessKey\":\"sk\",\
         \"SessionToken\":\"st\",\"Expiration\":\"2099-01-01T00:00:00Z\"}' \"$AWS_CONFIG_FILE\"\n",
    );
    ws.write_file("tools/sso-setup.sh", "#!/bin/sh\nexit 0\n");
    ws.write_build_file(
        "tools",
        r#"
target(name = "aws", driver = "bash", out = "aws",
       deps = {"s": "//@heph/fs:file@f=tools/aws.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
target(name = "sso_setup", driver = "bash", out = "sso-setup",
       deps = {"s": "//@heph/fs:file@f=tools/sso-setup.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
    write_credential(
        &ws,
        r#"heph.aws.sso_profile(profile = "dev",
              tools = ["//tools:aws", "//tools:sso_setup"], login = [["sso-setup", "dev"]],
              env = {"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"},
              present = {"env": {"K": "${access_key_id}"}})"#,
        r#"\"$K\""#,
    );
    let got = consumer_output(&ws).await?;
    assert!(
        got.ends_with("/tools/aws/config") && !got.contains("${workspace}"),
        "{got:?}"
    );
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
        r#"heph.aws.ecr_login(tools = "//tools:aws",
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
        "config config-helper --format=json --min-expiry=15m",
        r#"{"configuration":{"active_configuration":"default","properties":{"core":{"project":"p"}}},"credential":{"access_token":"ya29.fake","id_token":"idt","token_expiry":"2099-01-01T00:00:00Z"},"sentinels":{"config_sentinel":"/x/config_sentinel"}}"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tools = "//tools:gcloud",
              present = {"env": {"T": "${token}"}})"#,
        r#"\"$T\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.fake");

    // A helper's refresh of lapsed material: the source's re-run, keyed as
    // the first acquire was, reads that acquire's stored entry.
    let m = crate::credential_refresh::refresh_held(
        &ws.engine,
        "//auth:c",
        crate::credential_refresh::never_acquired(),
    )
    .await?;
    assert_eq!(m.fields.get("token").map(String::as_str), Some("ya29.fake"));
    // 2099-01-01T00:00:00Z: the reported end, not now + 45m.
    assert_eq!(m.expires_at, Some(4_070_908_800));
    Ok(())
}

/// `//tools:gcloud`, a fake whose `config config-helper --format=json
/// --min-expiry=15m` runs `helper` (shell) and whose `auth
/// print-access-token` prints `ya29.plain`; any other argv fails.
fn write_gcloud_with_fallback(ws: &Workspace, helper: &str) {
    ws.write_file(
        "tools/gcloud.sh",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             'config config-helper --format=json --min-expiry=15m') {helper} ;;\n\
             'auth print-access-token') echo ya29.plain ;;\n\
             *) echo \"unexpected argv: $*\" >&2; exit 3 ;;\n\
             esac\n"
        ),
    );
    ws.write_build_file(
        "tools",
        r#"
target(name = "gcloud", driver = "bash", out = "gcloud",
       deps = {"s": "//@heph/fs:file@f=tools/gcloud.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
}

/// The token `heph.gcp.access_token` acquires and when its material
/// expires, with the seconds since the epoch around the acquire.
async fn gcp_token_and_expiry(ws: &Workspace) -> anyhow::Result<(String, Option<u64>, u64, u64)> {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
    };
    write_credential(
        ws,
        r#"heph.gcp.access_token(tools = "//tools:gcloud",
              present = {"env": {"T": "${token}"}})"#,
        r#"\"$T\""#,
    );
    let before = now()?;
    let token = consumer_output(ws).await?;
    let after = now()?;
    // The stored entry of that acquire, as a helper's refresh reads it.
    let m = crate::credential_refresh::refresh_held(
        &ws.engine,
        "//auth:c",
        crate::credential_refresh::never_acquired(),
    )
    .await?;
    assert_eq!(m.fields.get("token"), Some(&token), "one acquire");
    Ok((token, m.expires_at, before, after))
}

/// `config-helper` is hidden. When it breaks (gone from this gcloud, or
/// printing something that is not its JSON), `heph.gcp.access_token` takes
/// `print-access-token`'s token instead and guesses it lives 5 minutes from
/// the fetch, rather than failing the build.
#[tokio::test]
async fn gcp_access_token_falls_back_to_print_access_token() -> anyhow::Result<()> {
    for (case, helper) in [
        (
            "config-helper exits non-zero",
            "echo 'ERROR: (gcloud.config) Invalid choice: config-helper' >&2; exit 2",
        ),
        (
            "config-helper prints garbage",
            "echo 'config-helper moved; see gcloud help'",
        ),
        (
            "config-helper prints no expiry that parses",
            "printf '{\"credential\":{\"access_token\":\"ya29.helper\",\"token_expiry\":\"soon\"}}'",
        ),
    ] {
        let ws = Workspace::new();
        write_gcloud_with_fallback(&ws, helper);
        let (token, expires_at, before, after) = gcp_token_and_expiry(&ws)
            .await
            .with_context(|| case.to_string())?;
        assert_eq!(token, "ya29.plain", "{case}");
        let at = expires_at.with_context(|| format!("{case}: no expiry"))?;
        assert!(
            (before + 300..=after + 300).contains(&at),
            "{case}: expires at {at}, not 5 minutes after the fetch ({before}..{after})"
        );
    }
    Ok(())
}

/// With a working `config-helper` beside it, the fallback never runs: the
/// token and the end are config-helper's.
#[tokio::test]
async fn gcp_access_token_prefers_config_helper_over_its_fallback() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_gcloud_with_fallback(
        &ws,
        "printf '{\"credential\":{\"access_token\":\"ya29.helper\",\
         \"token_expiry\":\"2099-01-01T00:00:00Z\"}}'",
    );
    let (token, expires_at, ..) = gcp_token_and_expiry(&ws).await?;
    assert_eq!(token, "ya29.helper");
    assert_eq!(expires_at, Some(4_070_908_800));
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
        "config config-helper --format=json --min-expiry=15m",
        r#"{"credential":{"access_token":"ya29.fake","token_expiry":"2099-01-01T00:00:00Z"}}"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tools = "//tools:gcloud", present = heph.gcp.token_env())"#,
        r#"\"$(cat \"$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE\"):$GOOGLE_OAUTH_ACCESS_TOKEN\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.fake:ya29.fake");
    Ok(())
}

/// `heph.gcp.access_token`'s `env` reaches `gcloud`, `${workspace}`
/// substituted: a workspace-owned `CLOUDSDK_CONFIG` is where the CLI reads
/// its login from. The fake prints the directory it was given as the token.
#[tokio::test]
async fn gcp_access_token_runs_with_its_env() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file(
        "tools/gcloud.sh",
        "#!/bin/sh\n\
         if [ \"$*\" != 'config config-helper --format=json --min-expiry=15m' ]; then\n\
         echo \"unexpected argv: $*\" >&2; exit 3; fi\n\
         printf '{\"credential\":{\"access_token\":\"%s\",\
         \"token_expiry\":\"2099-01-01T00:00:00Z\"}}' \"$CLOUDSDK_CONFIG\"\n",
    );
    ws.write_build_file(
        "tools",
        r#"
target(name = "gcloud", driver = "bash", out = "gcloud",
       deps = {"s": "//@heph/fs:file@f=tools/gcloud.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tools = ["//tools:gcloud"],
              login = [["gcloud", "auth", "login", "--no-browser"]],
              env = {"CLOUDSDK_CONFIG": "${workspace}/.gcloud"},
              present = {"env": {"T": "${token}"}})"#,
        r#"\"$T\""#,
    );
    let got = consumer_output(&ws).await?;
    assert!(
        got.ends_with("/.gcloud") && !got.contains("${workspace}"),
        "{got:?}"
    );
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
       sources = [heph.aws.sso_profile(profile = "main", tools = "//tools:aws")])"#,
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

/// A vendor function's `present` names the host's `helper` type, which
/// crosses the stable ABI by name: the host types it from the registered
/// presenters, so a setting the named presenter does not take — or a value
/// of the wrong type — fails evaluation naming it, as `heph.auth.*`'s own
/// `present` does.
#[tokio::test]
async fn a_vendor_functions_present_is_typed_by_the_registered_presenters() -> anyhow::Result<()> {
    let source = |present: &str| {
        format!(
            r#"heph.aws.sso_profile(profile = "main", tools = "//tools:aws", present = {present})"#
        )
    };
    let ws = Workspace::new();
    write_credential(
        &ws,
        &source(r#"{"helper": {"presenter": "oci.docker", "registries": ["ghcr.io"]}}"#),
        "x",
    );
    ws.get_spec("//auth:c")
        .await
        .context("a helper within its presenter's settings")?;
    for (present, names) in [
        (
            r#"{"helper": {"presenter": "oci.docker", "hosts": ["ghcr.io"]}}"#,
            "(`helper.hosts`: unknown field)",
        ),
        (
            r#"{"helper": {"presenter": "oci.docker", "registries": "ghcr.io"}}"#,
            "(`helper.registries`: string)",
        ),
    ] {
        let ws = Workspace::new();
        write_credential(&ws, &source(present), "x");
        let err = ws
            .get_spec("//auth:c")
            .await
            .err()
            .with_context(|| format!("{present} must be refused"))?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains("heph.aws.sso_profile: argument `present`") && msg.contains(names),
            "{names:?} in {msg}"
        );
    }
    Ok(())
}
