//! GKE and EKS through their vendors' exec plugins (option B), as processes.
//!
//! Option B gives a credential no function of its own: the vendor's kubeconfig
//! names an exec plugin (`gke-gcloud-auth-plugin`, `aws eks get-token`), the
//! consumer carries it as a tool, and the plugin reads the gcp or aws
//! credential heph presents. Both presentations are helpers, so the plugin
//! reaches the material through `heph __auth-helper` and the run's socket, and
//! a target that outlives its material gets fresh material there, from the CLI
//! re-run in the credential's kept sandbox (D6, D29). That last part is the
//! spec's `a_mid_run_helper_refresh_works` row ("the GKE and EKS step 6
//! case"): each test below makes two calls, the second after the first
//! material has lapsed. The last test is GKE on a laptop through
//! `heph.gcp.token_env(adc = False)`, which calls nothing back: one call, inside the
//! token's life. That file's refresh ahead is
//! `crates/e2e/tests/e2e/credential_refresh_ahead.rs`'s.
//!
//! Here rather than in `crates/e2e` because the helper is a process: the
//! presentation names `std::env::current_exe()`, which in-process is the test
//! harness, not `heph` (see `auth_helper.rs`). The vendor functions and
//! presenters come from the shipped `gcp` and `aws` cdylibs, by manifest.
//!
//! Every CLI is a fake tool target: no network, no vendor binary. A fake CLI
//! appends one file per run naming the `HOME` it saw and where it ran from; the
//! first run's material lapses a few seconds after it is minted, and it writes
//! that expiry, in Unix seconds, where the consumer waits for it.

mod common;

use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The first run's material lives this long. The skew margin is
/// `min(60s, lifetime/2)`, so it stays usable for six seconds after it is
/// minted: long enough for the consumer's first call to be served from it.
const FIRST_LIFETIME_SECS: u32 = 12;

/// The consumer: run the plugin (`$1`, its arguments after it) once, wait until
/// the first material's expiry has passed, then run it again. Each call's
/// stdout, stderr and exit status land in `$out`.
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

/// The part of every fake CLI that mints material: number this run, record
/// where it ran, and set `$e`, the expiry, short for the first run only.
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
            let manifest = self.ws.root().join(format!("heph-{p}-plugin.json"));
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
            // A missing file reads as empty: the exit-status check then fails,
            // naming the call.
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

    /// The consumer's two calls were served by the first and the second run
    /// of the minting CLI, and the second ran where the first did, in the
    /// credential's kept sandbox, with `HOME` (D29).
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

/// O12, option B for GKE, presented through the `gcp` helper presenter: an
/// executable-sourced external account whose executable is the heph helper
/// (`heph.gcp.workload_identity(...)` is the same document over a token file,
/// which calls nothing back: heph rewrites the file ahead of the token's
/// expiry instead). That presentation takes a subject token (`id_token`; a bearer access token is refused by
/// kind, I14), so the source is a fake `gcloud auth print-identity-token`,
/// a raw token with a source `ttl`. The fake `gke-gcloud-auth-plugin`, a tool
/// of the consumer, reads the document as Google's auth library does (through
/// `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, which gcloud, the real plugin's
/// default token provider, honours), runs the executable for the subject
/// token and prints an `ExecCredential`. Its second call comes after the first
/// token lapsed, and gets the token of gcloud's second run.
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

/// Option B for EKS. `heph.aws.sso_profile` over a fake `aws` (`configure
/// export-credentials`), presented as its default `heph.aws.process`
/// profile: an `AWS_CONFIG_FILE` whose `credential_process` is the heph
/// helper. The consumer runs the same fake `aws` as `aws eks get-token`, which
/// reads that config as the SDK does, runs the process and signs with the
/// access key it returns. Its second call comes after the first keys lapsed,
/// and signs with the keys of the second export.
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

/// O12, option B for GKE on a laptop: `heph.gcp.access_token` over a fake
/// gcloud (`config config-helper`), presented with
/// `heph.gcp.token_env(adc = False)`, which serves nothing. The
/// consumer carries gcloud and `gke-gcloud-auth-plugin` as tools; the fake
/// plugin asks gcloud for the token, as the real one does by default, and the
/// fake gcloud honours `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` as the real one's
/// `auth/access_token_file` does: the token is the file's, and the login is
/// not consulted. So the plugin's `ExecCredential` carries the token the
/// credential's fetch minted, and so does `GOOGLE_OAUTH_ACCESS_TOKEN`.
///
/// Nothing calls back, and the token outlives the run, so no refresh ahead
/// comes due: the token is the one presented when the target started, and
/// gcloud ran once, at the fetch, with `HOME`. (A run that nears the token's
/// expiry gets the file rewritten: `crates/e2e`'s
/// `token_env_file_is_refreshed_ahead_during_a_long_run`.) The token file is
/// gone once the run ends.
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
