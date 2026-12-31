//! The vendor plugins' BUILD functions, end to end: `heph.aws.*` and
//! `heph.gcp.*` declare an `exec` source over a tool target, and a consumer
//! receives what that tool printed. Each fake CLI is a tool target with the
//! name of the real one (`aws`, `gcloud`). It refuses any argv but the one the
//! function documents, so a run that succeeds ran exactly that command.
//!
//! The harness registers the functions over the same plugin interface that a
//! library's functions cross (`common::PRESENTER_PLUGINS`).
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use heph::engine::{OutputMatcher, ResultOptions};
use std::sync::Arc;
use std::time::Duration;

/// The time limit of every run here.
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

/// `//auth:c`, whose one source is `source`, and `//app:a`, an uncached
/// consumer that writes `print` to its output. `print` is a shell word over
/// the presented env, with its quotes escaped for the BUILD string.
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
    consumer_output_on(&ws.engine).await
}

/// [`consumer_output`], run on `engine`.
async fn consumer_output_on(engine: &Arc<heph::engine::Engine>) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let r = tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result_addr(
            engine.new_state(),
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

/// `heph.aws.sso_profile`'s `env` reaches the command with `${workspace}`
/// substituted. A second `tools` target is staged beside the first and does
/// not replace the `aws` the command runs.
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

/// `heph.aws.ecr_login` passes the registry's region. The CLI's raw output is
/// the password, and the username is the literal `AWS`.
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

/// `heph.gcp.access_token` reads `config-helper`'s JSON. It takes the token as
/// `bearer`, and the expiry that gcloud reports, not the ttl.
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

    // A helper refreshes expired material by re-running the source. The re-run
    // has the key of the first acquire, so it reads that acquire's stored
    // entry.
    let m = crate::credential_refresh::refresh_held(
        &ws.engine,
        "//auth:c",
        crate::credential_refresh::never_acquired(),
    )
    .await?;
    assert_eq!(m.fields.get("token").map(String::as_str), Some("ya29.fake"));
    // `2099-01-01T00:00:00Z`, the reported end, not now + 45m.
    assert_eq!(m.expires_at, Some(4_070_908_800));
    Ok(())
}

/// `config_helper = False` runs gcloud's documented `auth
/// print-access-token`, whose bare stdout is the `bearer` token. The command
/// reports no expiry, so the token lives `5m` from the fetch, the ttl of this
/// mode. `config-helper` never runs, because the fake refuses any other argv.
#[tokio::test]
async fn gcp_access_token_without_config_helper_reads_print_access_token() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(&ws, "gcloud", "auth print-access-token", "ya29.plain\n");
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tools = "//tools:gcloud", config_helper = False,
              present = {"env": {"T": "${token}"}})"#,
        r#"\"$T\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.plain");

    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let m = crate::credential_refresh::refresh_held(
        &ws.engine,
        "//auth:c",
        crate::credential_refresh::never_acquired(),
    )
    .await?;
    assert_eq!(
        m.fields.get("token").map(String::as_str),
        Some("ya29.plain")
    );
    let expires = m.expires_at.context("a ttl gives an expiry")?;
    // The ttl counts from the fetch, which is no later than now and no earlier
    // than the consumer's run. So the expiry is at most 5 minutes from now, and
    // never the 45m default.
    assert!(
        expires <= before + 5 * 60 + 5 && expires + 120 >= before + 5 * 60,
        "expires {expires}, now {before}"
    );
    Ok(())
}

/// `heph.gcp.token_env(adc = False)` presents the access token that
/// `heph.gcp.access_token` acquired, twice: in the file that
/// `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` names, and in
/// `GOOGLE_OAUTH_ACCESS_TOKEN`.
#[tokio::test]
async fn gcp_token_env_without_adc_presents_the_token_file_and_the_variable() -> anyhow::Result<()>
{
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "gcloud",
        "config config-helper --format=json --min-expiry=15m",
        r#"{"credential":{"access_token":"ya29.fake","token_expiry":"2099-01-01T00:00:00Z"}}"#,
    );
    write_credential(
        &ws,
        r#"heph.gcp.access_token(tools = "//tools:gcloud",
              present = heph.gcp.token_env(adc = False))"#,
        r#"\"$(cat \"$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE\"):$GOOGLE_OAUTH_ACCESS_TOKEN\""#,
    );
    assert_eq!(consumer_output(&ws).await?, "ya29.fake:ya29.fake");
    Ok(())
}

/// `heph.gcp.access_token`'s `env` reaches `gcloud` with `${workspace}`
/// substituted, so the CLI can read its login from a `CLOUDSDK_CONFIG` in the
/// workspace. The fake prints the directory it was given as the token.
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

/// The script lines that a consumer of the listener runs before its own. They
/// use bash's own `/dev/tcp`, so no HTTP client has to be on its `PATH`. They
/// read the listener's address (`$HP`) and secret (`$RT`) from the presented
/// ADC document, as a library does.
///
/// `post FORM` POSTs a form to `/token`, as an ADC library does to refresh the
/// authorized-user document, and prints the status and the body on one line.
/// `ask PATH HEADERS` does the same for a GET.
const PROBE_LIB: &str = r#"
adc=$(cat "$GOOGLE_APPLICATION_CREDENTIALS")
[[ $adc =~ \"token_url\":\"http://([^/\"]+)/token\" ]] && HP=${BASH_REMATCH[1]}
[[ $adc =~ \"refresh_token\":\"([^\"]+)\" ]] && RT=${BASH_REMATCH[1]}
send() {
  local status line
  exec 3<>"/dev/tcp/${HP%:*}/${HP##*:}"
  printf "$@" >&3
  read -r _ status _ <&3
  while IFS= read -r line <&3 && [ "${line%$'\r'}" != "" ]; do :; done
  printf '%s %s\n' "$status" "$(cat <&3)"
  exec 3<&-
}
ask() {
  send 'GET %s HTTP/1.1\r\nHost: %s\r\n%sConnection: close\r\n\r\n' "$1" "$HP" "$2"
}
post() {
  send 'POST /token HTTP/1.1\r\nHost: %s\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$HP" "${#1}" "$1"
}
"#;

/// What the consumer of [`gcp_token_env_with_adc_serves_the_token`] runs,
/// after [`PROBE_LIB`]. The last request is one that a GCE metadata client
/// sends.
const ADC_PROBE: &str = r#"
echo "host=$HP"
echo "oauth=${GOOGLE_OAUTH_ACCESS_TOKEN-unset}"
echo "tf=${GOOGLE_CREDENTIALS-unset},${GOOGLE_CLOUD_KEYFILE_JSON-unset},${GCLOUD_KEYFILE_JSON-unset}"
echo "file=$(cat "$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE")"
echo "adc=$adc"
post "grant_type=refresh_token&refresh_token=$RT"
post "grant_type=refresh_token&refresh_token=guess"
ask /computeMetadata/v1/instance/service-accounts/default/token $'Metadata-Flavor: Google\r\n'
"#;

/// `heph.gcp.token_env()` uses ADC by default. ADC's first source,
/// `GOOGLE_APPLICATION_CREDENTIALS`, names an authorized-user document. Its
/// refresh goes to heph's loopback token endpoint with the run's secret. The
/// target POSTs that form, as a library does, and gets the acquired token.
///
/// A guessed secret gets a 401 and a GCE metadata client's request gets a 404,
/// both without the token. gcloud's token file is still there. Terraform
/// prefers `GOOGLE_OAUTH_ACCESS_TOKEN`, a copy that never renews, over ADC. So
/// that variable is empty, as are Terraform's other credential variables.
#[tokio::test]
async fn gcp_token_env_with_adc_serves_the_token() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_adc_credential(&ws);
    write_probe_consumer(&ws, "cache = False");
    let out = consumer_output(&ws).await?;
    let lines: Vec<&str> = out.lines().collect();
    let [host, oauth, tf, file, adc, refreshed, guessed, metadata] = lines.as_slice() else {
        panic!("unexpected output:\n{out}");
    };
    let address = host.strip_prefix("host=").expect(&out);
    let port = address.strip_prefix("127.0.0.1:").expect(&out);
    assert!(port.parse::<u16>().is_ok_and(|p| p != 0), "{out}");
    // The variable is set but empty. Terraform reads that as unset and uses
    // ADC.
    assert_eq!(*oauth, "oauth=", "{out}");
    assert_eq!(*tf, "tf=,,", "{out}");
    assert_eq!(*file, "file=ya29.fake", "{out}");
    let adc: serde_json::Value =
        serde_json::from_str(adc.strip_prefix("adc=").expect(&out)).context("the ADC document")?;
    let secret = adc["refresh_token"].as_str().expect(&out);
    assert!(secret.len() >= 32, "{out}");
    assert_eq!(
        adc,
        serde_json::json!({
            "type": "external_account_authorized_user",
            "client_id": "heph",
            "client_secret": "heph-listener",
            "refresh_token": secret,
            "token_url": format!("http://{address}/token"),
        })
    );
    assert!(
        refreshed.starts_with("200 ") && refreshed.contains(r#""access_token":"ya29.fake""#),
        "{out}"
    );
    assert!(refreshed.contains(r#""token_type":"Bearer""#), "{out}");
    for refused in [(guessed, "401 "), (metadata, "404 ")] {
        assert!(
            refused.0.starts_with(refused.1) && !refused.0.contains("ya29"),
            "{out}"
        );
    }
    Ok(())
}

/// `//auth:c`: a fake gcloud's token presented with `token_env()`, whose
/// default is ADC.
fn write_adc_credential(ws: &Workspace) {
    write_fake_cli(
        ws,
        "gcloud",
        "config config-helper --format=json --min-expiry=15m",
        r#"{"credential":{"access_token":"ya29.fake","token_expiry":"2099-01-01T00:00:00Z"}}"#,
    );
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential", sources = [
    heph.gcp.access_token(tools = "//tools:gcloud",
                          present = heph.gcp.token_env()),
])"#,
    );
}

/// `//app:a`, which runs [`ADC_PROBE`], with `extra` on the target.
fn write_probe_consumer(ws: &Workspace, extra: &str) {
    write_script_consumer(ws, ADC_PROBE, extra);
}

/// `//app:a`, which runs `script` after [`PROBE_LIB`] and writes the stdout to
/// its output, with `extra` on the target.
fn write_script_consumer(ws: &Workspace, script: &str, extra: &str) {
    ws.write_file("app/probe.sh", &format!("{PROBE_LIB}{script}"));
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = "o.txt", {extra},
       credentials = ["//auth:c"],
       deps = {{"s": "//@heph/fs:file@f=app/probe.sh"}},
       run = [". $SRC_S > o.txt"])"#
        ),
    );
}

/// The listener's port and secret change on every run and reach no key. Two
/// runs on two engines present different listeners, but the consumer's def
/// hash and hashin stay the same.
#[tokio::test]
async fn gcp_adc_listener_reaches_no_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_adc_credential(&ws);
    write_probe_consumer(&ws, "cache = False");
    let engine = Arc::clone(&ws.engine);
    let before = consumer_hashes(&engine).await?;
    let first = consumer_output(&ws).await?;
    let reopened = ws.reopen()?;
    assert_eq!(
        consumer_hashes(&reopened).await?,
        before,
        "def hash and hashin"
    );
    let second = consumer_output_on(&reopened).await?;
    let adc = |out: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix("adc="))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("no document in:\n{out}"))
    };
    assert_ne!(adc(&first), adc(&second), "each run its own listener");
    assert_eq!(
        consumer_hashes(&reopened).await?,
        before,
        "def hash and hashin"
    );
    Ok(())
}

/// A `GOOGLE_APPLICATION_CREDENTIALS` that the target sets itself would
/// silently replace the presented document. It is refused with an error that
/// names the variable.
#[tokio::test]
async fn gcp_adc_refuses_a_target_setting_the_adc_variable() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_adc_credential(&ws);
    write_probe_consumer(
        &ws,
        r#"cache = False, env = {"GOOGLE_APPLICATION_CREDENTIALS": "/home/me/adc.json"}"#,
    );
    let e = format!(
        "{:#}",
        consumer_output(&ws)
            .await
            .expect_err("the target's own ADC")
    );
    assert!(
        e.contains("presents `GOOGLE_APPLICATION_CREDENTIALS`, but this target already sets it"),
        "{e}"
    );
    Ok(())
}

/// A Terraform credential variable that the target inherits would silently
/// take priority over ADC, and so over heph. The credential presents that
/// variable empty, so an inherited one conflicts with it. It is refused with
/// an error that names the variable.
#[tokio::test]
async fn gcp_adc_refuses_an_inherited_terraform_token() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_adc_credential(&ws);
    write_probe_consumer(
        &ws,
        r#"cache = False, env = {"GOOGLE_OAUTH_ACCESS_TOKEN": "ya29.someone-elses"}"#,
    );
    let e = format!(
        "{:#}",
        consumer_output(&ws)
            .await
            .expect_err("the target's own Terraform token")
    );
    assert!(
        e.contains("presents `GOOGLE_OAUTH_ACCESS_TOKEN`, but this target already sets it"),
        "{e}"
    );
    Ok(())
}

/// The hand-written form in docs/plugins/gcp.md evaluates, and its token
/// endpoint answers the presented secret with the token.
#[tokio::test]
async fn gcp_adc_hand_written_helper_serves_the_token() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_fake_cli(
        &ws,
        "gcloud",
        "config config-helper --format=json --min-expiry=15m",
        r#"{"credential":{"access_token":"ya29.fake","token_expiry":"2099-01-01T00:00:00Z"}}"#,
    );
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential", sources = [
    heph.gcp.access_token(tools = "//tools:gcloud", present = {
        "files": {"access-token": "${token}"},
        "env": {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}"},
        "helper": {"presenter": "gcp.adc"},
    }),
])"#,
    );
    write_script_consumer(
        &ws,
        r#"
post "grant_type=refresh_token&refresh_token=$RT"
"#,
        "cache = False",
    );
    let out = consumer_output(&ws).await?;
    assert!(
        out.starts_with("200 ") && out.contains(r#""access_token":"ya29.fake""#),
        "{out}"
    );
    Ok(())
}

/// The presented document holds the listener's secret. Like the material, the
/// secret is scrubbed from everything a failed run leaves: its log, the CI box
/// and report, `run --json` and `inspect failure --json`. The run prints the
/// document. It also prints the secret one character at a time, so that the
/// test can read it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gcp_adc_secret_is_scrubbed_from_a_failure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_adc_credential(&ws);
    ws.write_file(
        "app/fail.sh",
        r#"
adc=$(cat "$GOOGLE_APPLICATION_CREDENTIALS")
echo "adc=$adc"
echo "adc=$adc" >&2
[[ $adc =~ \"refresh_token\":\"([^\"]+)\" ]] && rt=${BASH_REMATCH[1]}
spelled=""
for ((i = 0; i < ${#rt}; i++)); do spelled+="${rt:i:1}-"; done
echo "spelled=$spelled"
exit 3
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"],
       deps = {"s": "//@heph/fs:file@f=app/fail.sh"},
       run = [". $SRC_S"])"#,
    );
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let m = heph::htmatcher::Matcher::Addr(addr.clone());
    let run = crate::run_json::run_json(&ws.engine, &m, &["--json"], None).await;
    assert!(run.res.is_err(), "//app:a must fail");
    ws.engine.failure_slots().writes_drained().await;
    let log = std::fs::read_to_string(ws.engine.failure_slots().slot_dir(&addr).join("log.txt"))
        .context("//app:a's log")?;
    let secret: String = log
        .lines()
        .find_map(|l| l.strip_prefix("spelled="))
        .unwrap_or_else(|| panic!("no spelled secret in:\n{log}"))
        .replace('-', "");
    assert!(secret.len() >= 32, "{log}");
    assert!(
        log.contains(r#""refresh_token":"[redacted]""#),
        "the document, its secret scrubbed: {log}"
    );
    assert!(
        run.boxes.contains("[redacted]"),
        "the CI box's tail: {}",
        run.boxes
    );
    for (what, text) in [
        ("the log", log.clone()),
        ("the CI boxes", run.boxes.clone()),
        ("the report", run.report.clone()),
        ("run --json", serde_json::to_string(&run.entries)?),
        (
            "inspect failure --json",
            crate::failure_secrets::inspect_json(&ws.engine, "//app:a")?,
        ),
    ] {
        assert!(!text.contains(&secret), "{what} holds the secret:\n{text}");
    }
    Ok(())
}

/// The consumer's def hash and hashin.
async fn consumer_hashes(engine: &Arc<heph::engine::Engine>) -> anyhow::Result<(Vec<u8>, String)> {
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let def = Arc::clone(engine)
        .get_def(engine.new_state(), &addr)
        .await?;
    let hashin = Arc::clone(engine)
        .meta(engine.new_state(), &addr)
        .await?
        .hashin;
    Ok((def.target_def.hash.clone(), hashin))
}

/// A vendor function exists only once its plugin is configured, and the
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
/// crosses the plugin interface by name. The host types it from the registered
/// presenters. So a setting that the named presenter does not take, or a value
/// of the wrong type, fails evaluation with an error that names it. The
/// `present` of `heph.auth.*` does the same.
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
