//! GKE and EKS through their vendors' exec plugins, as processes.
//!
//! No heph function makes the cluster's token here. The vendor's kubeconfig
//! names an exec plugin (`gke-gcloud-auth-plugin`, `aws eks get-token`), and the
//! consumer has it as a tool. The plugin reads the gcp or aws credential that
//! heph presents.
//!
//! In the first two tests the presentation is a helper: the plugin gets the
//! material through `heph __auth-helper` and the run's socket. A target that
//! outlives its material gets new material there, because heph runs the CLI again
//! in the credential's kept sandbox. So each of these tests makes two calls, the
//! second after the first material has expired.
//!
//! The last test is GKE on a laptop through `heph.gcp.token_env(adc = False)`,
//! which never calls heph back. It makes one call, before the token expires.
//! `crates/e2e/tests/e2e/credential_refresh_ahead.rs` tests how heph refreshes
//! that token file ahead of its expiry.
//!
//! These tests are not in `crates/e2e` because the helper is a process. The
//! presentation names `std::env::current_exe()`, which in-process is the test
//! harness and not `heph` (see `auth_helper.rs`). The vendor functions and
//! presenters come from the shipped `gcp` and `aws` cdylibs, by manifest.
//!
//! Every CLI is a fake tool target, so there is no network and no vendor binary.
//! A fake CLI writes one file per run, with the `HOME` it saw and the path it ran
//! from. The first run's material expires a few seconds after it is minted. That
//! run writes the expiry, in Unix seconds, to a file that the consumer reads.

mod common;

use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The lifetime of the first run's material. The skew margin is
/// `min(60s, lifetime/2)`, so the material stays usable for six seconds after it
/// is minted. That is long enough for the consumer's first call to get it.
const FIRST_LIFETIME_SECS: u32 = 12;

/// The consumer: run the plugin (`$1`, its arguments after it) once, wait until
/// the first material's expiry has passed, then run it again. Each call's
/// stdout, stderr and exit status go to files in `$out`.
const CONSUMER_SH: &str = r#"
call() {
    n="$1"; shift
    # `|| c=$?`: a failing call is reported by the test, not by `set -e`.
    c=0; "$@" > "$out/call$n.out" 2> "$out/call$n.err" || c=$?
    echo "$c" > "$out/call$n.code"
}
call 1 "$@"
e=$(cat "$expiry")
while [ "$(date +%s)" -le "$e" ]; do sleep 0.2; done
call 2 "$@"
"#;

/// The part of every fake CLI that mints material. It numbers this run, records
/// where it ran, and sets `$e`, the expiry. Only the first run's expiry is short.
fn mint_prelude(runs: &Path, expiry: &Path) -> String {
    format!(
        r#"n=1; while [ -e '{runs}/'"$n" ]; do n=$((n+1)); done
printf '%s\n%s\n' "$HOME" "$0" > '{runs}/'"$n"
if [ "$n" = 1 ]; then e=$(( $(date +%s) + {FIRST_LIFETIME_SECS} )); echo "$e" > '{expiry}'
else e=$(( $(date +%s) + 600 )); fi
"#,
        runs = runs.display(),
        expiry = expiry.display(),
    )
}

/// Paths one fixture shares between its fakes, its consumer and the test.
struct Fixture {
    ws: Workspace,
    /// One file per run of the minting CLI: its `HOME`, then its own path.
    runs: PathBuf,
    /// The first material's expiry, in Unix seconds.
    expiry: PathBuf,
    /// Where the consumer's calls write.
    out: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let ws = Workspace::new().expect("workspace");
        let runs = ws.root().join("runs");
        let out = ws.root().join("out");
        std::fs::create_dir_all(&runs).expect("runs dir");
        std::fs::create_dir_all(&out).expect("out dir");
        let expiry = ws.root().join("expiry");
        Self {
            ws,
            runs,
            expiry,
            out,
        }
    }

    /// Configure the shipped cdylib of each plugin in `plugins`, by manifest.
    fn configure(&self, dist: &Dist, plugins: &[&str]) {
        let mut cfg = BASE_CONFIG.to_string();
        for p in plugins {
            let dylib = dist.plugin(p);
            assert!(dylib.is_file(), "missing {}", dylib.display());
            let manifest = self.ws.root().join(format!("plugin-{p}.json"));
            let sum = sha256_file(&dylib).expect("hash cdylib");
            write_manifest(&manifest, p, &dylib, Some(&sum)).expect("write manifest");
            writeln!(cfg, "  - path: {}", manifest.display()).expect("write to a String");
        }
        self.ws.config(&cfg).expect("write config");
    }

    /// `//tools:<name>`: the script at `tools/<name>.sh`, as an executable
    /// named `<name>`.
    fn tool(&self, name: &str, script: &str) -> String {
        self.ws
            .write(format!("tools/{name}.sh"), &format!("#!/bin/sh\n{script}"))
            .expect("write tool script");
        format!(
            r#"target(name = "{name}", driver = "bash", out = "{name}",
       deps = {{"s": "//@heph/fs:file@f=tools/{name}.sh"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#
        )
    }

    /// `//app:deploy`: a consumer of `//auth:cred` that runs [`CONSUMER_SH`]
    /// with `call` (a tool from `tools`) as the plugin.
    fn consumer(&self, tools: &[&str], call: &str) {
        let script = self.ws.root().join("consumer.sh");
        std::fs::write(&script, CONSUMER_SH).expect("write consumer");
        let tools = tools
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(", ");
        self.ws
            .write(
                "app/BUILD",
                &format!(
                    r#"target(name = "deploy", driver = "bash", cache = False, out = [],
       credentials = ["//auth:cred"],
       tools = [{tools}],
       run = ["out='{out}'; expiry='{expiry}'; set -- {call}; . '{script}'"])
"#,
                    out = self.out.display(),
                    expiry = self.expiry.display(),
                    script = script.display(),
                ),
            )
            .expect("write app BUILD");
    }

    /// Run the consumer and return each call's stdout, after checking that
    /// both calls succeeded.
    fn deploy(&self, dist: &Dist) -> [String; 2] {
        let run = self.ws.run(dist, &["run", "//app:deploy"]).expect("run");
        assert!(run.status.success(), "{}", describe(&run));
        [1, 2].map(|n| {
            // A missing file reads as empty. The exit-status check then fails
            // and names the call.
            let read = |ext: &str| {
                std::fs::read_to_string(self.out.join(format!("call{n}.{ext}"))).unwrap_or_default()
            };
            assert_eq!(read("code").trim(), "0", "call {n}: {}", read("err"));
            read("out")
        })
    }

    /// Each run of the minting CLI: the `HOME` it saw and its own path.
    fn mint_runs(&self) -> Vec<(String, String)> {
        let mut runs: Vec<(u32, (String, String))> = std::fs::read_dir(&self.runs)
            .expect("read runs")
            .flatten()
            .map(|e| {
                let n = e.file_name().to_string_lossy().parse().expect("run number");
                let text = std::fs::read_to_string(e.path()).expect("read run");
                let mut lines = text.lines().map(str::to_string);
                let home = lines.next().unwrap_or_default();
                let at = lines.next().unwrap_or_default();
                (n, (home, at))
            })
            .collect();
        runs.sort_by_key(|(n, _)| *n);
        runs.into_iter().map(|(_, r)| r).collect()
    }

    /// Check that the consumer's first call got the material of the minting CLI's
    /// first run, and the second call that of its second run. The second run must
    /// use the credential's kept sandbox, as the first did, and both get `HOME`.
    fn assert_refreshed_in_the_kept_sandbox(
        &self,
        calls: &[String; 2],
        token: impl Fn(u32) -> String,
    ) {
        assert!(calls[0].contains(&token(1)), "first call: {}", calls[0]);
        assert!(
            calls[1].contains(&token(2)),
            "the call after the lapse got fresh material: {}",
            calls[1]
        );
        let runs = self.mint_runs();
        let [(home1, at1), (home2, at2)] = <[(String, String); 2]>::try_from(runs)
            .expect("the CLI ran twice: at the fetch and at the refresh");
        let home = self.ws.home().display().to_string();
        assert_eq!(home1, home, "the fetch ran the CLI with HOME");
        assert_eq!(home2, home, "the refresh ran the CLI with HOME");
        assert_eq!(
            at1, at2,
            "the refresh re-ran the CLI in the sandbox the fetch kept"
        );
        assert!(
            at2.contains("/auth/fetch/"),
            "the kept fetch sandbox: {at2}"
        );
    }
}

/// GKE's exec plugin with the `gcp` helper presenter. The presentation is an
/// external account document whose executable is the heph helper.
/// `heph.gcp.workload_identity(...)` presents the same document over a token
/// file. That one never calls heph back: heph rewrites the file ahead of the
/// token's expiry.
///
/// The presentation takes a subject token (`id_token`) and refuses a bearer
/// access token because of its kind. So the source is a fake `gcloud auth
/// print-identity-token`: a raw token with a source `ttl`.
///
/// The fake `gke-gcloud-auth-plugin` is a tool of the consumer. It reads the
/// document as Google's auth library does, through
/// `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. gcloud, the real plugin's default
/// token provider, reads that variable too. The fake then runs the executable
/// for the subject token and prints an `ExecCredential`. Its second call comes
/// after the first token expired, and gets the token of gcloud's second run.
#[test]
fn gke_option_b_with_fake_gcloud_and_plugin() {
    let dist = Dist::locate();
    let f = Fixture::new();
    f.configure(&dist, &["gcp"]);
    let gcloud = f.tool(
        "gcloud",
        &format!(
            r#"[ "$*" = "auth print-identity-token" ] || {{ echo "unexpected: $*" >&2; exit 64; }}
{prelude}printf 'gcp-%s' "$n"
"#,
            prelude = mint_prelude(&f.runs, &f.expiry)
        ),
    );
    let plugin = f.tool(
        "gke-gcloud-auth-plugin",
        r#"doc=$(tr -d '\n' < "$CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE")
cmd=$(printf '%s' "$doc" | sed -n 's/.*"command": *"\([^"]*\)".*/\1/p')
[ -n "$cmd" ] || { echo "no executable in the external account: $doc" >&2; exit 2; }
[ "$GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES" = 1 ] || { echo "executables not allowed" >&2; exit 4; }
resp=$(eval "$cmd") || exit 3
tok=$(printf '%s' "$resp" | sed -n 's/.*"id_token": *"\([^"]*\)".*/\1/p')
printf '{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"%s"}}' "$tok"
"#,
    );
    f.ws.write("tools/BUILD", &format!("{gcloud}\n{plugin}"))
        .expect("write tools BUILD");
    f.ws.write(
        "auth/BUILD",
        &format!(
            r#"target(name = "cred", driver = "auth.credential",
       sources = [heph.auth.exec(["gcloud", "auth", "print-identity-token"],
                                 kind = "id_token", ttl = "{FIRST_LIFETIME_SECS}s",
                                 tools = ["//tools:gcloud"])],
       present = {{"helper": {{"presenter": "gcp",
                             "audience": "//iam.googleapis.com/projects/1/x"}}}})
"#
        ),
    )
    .expect("write auth BUILD");
    f.consumer(
        &["//tools:gke-gcloud-auth-plugin"],
        "gke-gcloud-auth-plugin",
    );

    let calls = f.deploy(&dist);
    for c in &calls {
        let doc: serde_json::Value = serde_json::from_str(c).expect("an ExecCredential");
        assert_eq!(doc["kind"], "ExecCredential", "{c}");
    }
    f.assert_refreshed_in_the_kept_sandbox(&calls, |n| format!("\"token\":\"gcp-{n}\""));
}

/// EKS's exec plugin with `heph.aws.sso_profile` over a fake `aws` (`configure
/// export-credentials`). The presentation is the default `heph.aws.process`
/// profile: an `AWS_CONFIG_FILE` whose `credential_process` is the heph helper.
///
/// The consumer runs the same fake `aws` as `aws eks get-token`. It reads that
/// config as the SDK does, runs the process and signs with the access key it
/// returns. Its second call comes after the first keys expired, and signs with
/// the keys of the second export.
#[test]
fn eks_option_b_with_fake_aws_and_plugin() {
    let dist = Dist::locate();
    let f = Fixture::new();
    f.configure(&dist, &["aws"]);
    let aws = f.tool(
        "aws",
        &format!(
            r#"case "$*" in
"configure export-credentials --profile main --format process")
{prelude}printf '{{"Version":1,"AccessKeyId":"AKIA%s","SecretAccessKey":"s%s","SessionToken":"t%s","Expiration":"%s"}}' "$n" "$n" "$n" "$e"
;;
"eks get-token --cluster-name prod")
cmd=$(sed -n 's/^credential_process *= *//p' "$AWS_CONFIG_FILE" | head -n 1)
[ -n "$cmd" ] || {{ echo "no credential_process in $AWS_CONFIG_FILE" >&2; exit 2; }}
resp=$(eval "$cmd") || exit 3
key=$(printf '%s' "$resp" | sed -n 's/.*"AccessKeyId": *"\([^"]*\)".*/\1/p')
printf '{{"kind":"ExecCredential","apiVersion":"client.authentication.k8s.io/v1beta1","status":{{"token":"k8s-aws-v1.%s"}}}}' "$key"
;;
*) echo "unexpected: $*" >&2; exit 64 ;;
esac
"#,
            prelude = mint_prelude(&f.runs, &f.expiry)
        ),
    );
    f.ws.write("tools/BUILD", &aws).expect("write tools BUILD");
    f.ws.write(
        "auth/BUILD",
        r#"target(name = "cred", driver = "auth.credential",
       sources = [heph.aws.sso_profile(profile = "main", tools = "//tools:aws")])
"#,
    )
    .expect("write auth BUILD");
    f.consumer(&["//tools:aws"], "aws eks get-token --cluster-name prod");

    let calls = f.deploy(&dist);
    f.assert_refreshed_in_the_kept_sandbox(&calls, |n| format!("k8s-aws-v1.AKIA{n}\""));
}

/// GKE's exec plugin on a laptop: `heph.gcp.access_token` over a fake gcloud
/// (`config config-helper`). `heph.gcp.token_env(adc = False)` presents it, and
/// has no helper that calls heph back.
///
/// The consumer has gcloud and `gke-gcloud-auth-plugin` as tools. The fake plugin
/// asks gcloud for the token, as the real one does by default. The fake gcloud
/// takes the token from `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` and ignores the login,
/// as the real one's `auth/access_token_file` property does. So the plugin's
/// `ExecCredential` has the token that the credential's fetch minted, and so does
/// `GOOGLE_OAUTH_ACCESS_TOKEN`.
///
/// The token outlives the run, so heph never refreshes it. gcloud runs once, at
/// the fetch, with `HOME`. For a run that comes near the token's expiry, see
/// `token_env_file_is_refreshed_ahead_during_a_long_run` in `crates/e2e`. The
/// token file is gone once the run ends.
#[test]
fn gke_option_b_with_access_token_and_token_env() {
    let dist = Dist::locate();
    let f = Fixture::new();
    f.configure(&dist, &["gcp"]);
    let gcloud = f.tool(
        "gcloud",
        &format!(
            r#"case "$*" in "config config-helper --format=json"|"config config-helper --format=json --min-expiry=15m") ;; *) echo "unexpected: $*" >&2; exit 64 ;; esac
if [ -n "$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE" ]; then
    printf '{{"credential":{{"access_token":"%s"}}}}' "$(cat "$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE")"
    exit 0
fi
{prelude}printf '{{"credential":{{"access_token":"gcp-at-%s","token_expiry":"2099-01-01T00:00:00Z"}}}}' "$n"
"#,
            prelude = mint_prelude(&f.runs, &f.expiry)
        ),
    );
    let plugin = f.tool(
        "gke-gcloud-auth-plugin",
        r#"resp=$(gcloud config config-helper --format=json) || exit 3
tok=$(printf '%s' "$resp" | sed -n 's/.*"access_token": *"\([^"]*\)".*/\1/p')
[ -n "$tok" ] || { echo "no access_token from gcloud: $resp" >&2; exit 2; }
printf '{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"%s"}}' "$tok"
"#,
    );
    f.ws.write("tools/BUILD", &format!("{gcloud}\n{plugin}"))
        .expect("write tools BUILD");
    f.ws.write(
        "auth/BUILD",
        r#"target(name = "cred", driver = "auth.credential",
       sources = [heph.gcp.access_token(tools = "//tools:gcloud",
                                         present = heph.gcp.token_env(adc = False))])
"#,
    )
    .expect("write auth BUILD");
    f.ws.write(
        "app/BUILD",
        &format!(
            r#"target(name = "deploy", driver = "bash", cache = False, out = [],
       credentials = ["//auth:cred"],
       tools = ["//tools:gcloud", "//tools:gke-gcloud-auth-plugin"],
       run = ["out='{out}'",
              "gke-gcloud-auth-plugin > \"$out/exec.json\"",
              "printf '%s' \"$GOOGLE_OAUTH_ACCESS_TOKEN\" > \"$out/env\"",
              "printf '%s' \"$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE\" > \"$out/path\""])
"#,
            out = f.out.display(),
        ),
    )
    .expect("write app BUILD");

    let run = f.ws.run(&dist, &["run", "//app:deploy"]).expect("run");
    assert!(run.status.success(), "{}", describe(&run));
    let read = |name: &str| std::fs::read_to_string(f.out.join(name)).expect(name);
    let exec: serde_json::Value =
        serde_json::from_str(&read("exec.json")).expect("an ExecCredential");
    assert_eq!(exec["kind"], "ExecCredential", "{exec}");
    assert_eq!(
        exec["status"]["token"], "gcp-at-1",
        "the plugin, through gcloud, read the presented token file"
    );
    assert_eq!(read("env"), "gcp-at-1", "GOOGLE_OAUTH_ACCESS_TOKEN");
    let path = read("path");
    assert!(path.ends_with("/access-token"), "the token file: {path}");
    assert!(
        !Path::new(&path).exists(),
        "the token file is removed at run end: {path}"
    );
    let home = f.ws.home().display().to_string();
    let homes: Vec<String> = f.mint_runs().into_iter().map(|(h, _)| h).collect();
    assert_eq!(
        homes,
        [home],
        "gcloud minted once, at the fetch, with HOME: no refresh came due"
    );
}
