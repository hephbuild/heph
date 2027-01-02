//! The CAs of a machine reach the run that downloads, and nothing that is
//! recorded.

use super::log_tests::{Format, fake, parse_config, run_with_cas, script};
use super::root_tests::{env_naming_store_paths, fake_nix};
use super::*;
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;

in_both_formats!(
    #[tokio::test(flavor = "multi_thread")]
    neither_a_ca_nor_its_absence_changes_the_key_or_runner_json,
    the_first_run_downloads_what_the_recorded_run_uses,
    a_failed_first_run_fails_the_target_as_a_single_run_does,
    a_failed_recorded_run_says_that_it_has_no_cas_on_purpose,
    the_nix_that_roots_gets_the_cas_and_returns_the_same,
    a_cancel_ends_either_run,
);

/// The shell line that appends the CA variables of this process to `file`.
pub(super) fn note_cas(file: &Path) -> String {
    let vars = CA_VARS.iter().map(|name| format!("{name}=${{{name}-}}"));
    let vars = vars.collect::<Vec<_>>().join(" ");
    format!("echo \"{vars}\" >> '{}'", file.display())
}

/// What [`note_cas`] writes for a process that has `set`.
pub(super) fn noted(set: &[(&str, &str)]) -> String {
    let value = |name| set.iter().find(|(n, _)| *n == name).map_or("", |(_, v)| v);
    let vars = CA_VARS
        .iter()
        .map(|name| format!("{name}={}", value(*name)));
    vars.collect::<Vec<_>>().join(" ")
}

struct Ran {
    hash: Vec<u8>,
    /// The bytes of `runner.json`, or the error of the run.
    runner_json: anyhow::Result<String>,
    /// The CA variables of each `devenv` process, in order.
    runs: Vec<String>,
}

/// Parse and run one target on a machine whose environment has `host`, with a
/// `devenv` that notes its CA variables and then does `body`.
async fn ran(
    format: Format,
    dir: &Path,
    host: &[(&str, &str)],
    ca_bundle: Option<&str>,
    config: &[(&str, Value)],
    body: &str,
) -> Ran {
    let runs = dir.join("runs");
    let out = dir.join("sandbox/ws/pkg").join(OUT_FILE);
    for earlier in [&runs, &out] {
        if earlier.exists() {
            std::fs::remove_file(earlier).expect("remove what an earlier run left");
        }
    }
    let mut driver = fake(format, dir, &format!("{}\n{body}", note_cas(&runs)));
    let env = driver.host_env.as_mut().expect("the fake has one");
    env.extend(host.iter().map(|(k, v)| ((*k).to_owned(), v.into())));

    let def = parse_config(&driver, "//pkg:env", config.iter().cloned()).await;
    let ctoken = StdCancellationToken::new();
    let bundle = ca_bundle.map(Path::new);
    let (res, stdout, _) = run_with_cas(&driver, dir, true, &def, bundle, &ctoken).await;
    assert_eq!(stdout, "", "the environment is never in the log");
    assert_eq!(out.exists(), res.is_ok());
    Ran {
        hash: def.hash,
        runner_json: res.map(|_| std::fs::read_to_string(&out).expect("runner.json")),
        runs: lines(&runs),
    }
}

fn lines(file: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn mode(mode: &str) -> (&'static str, Value) {
    ("mode", Value::String(mode.to_owned()))
}

fn pass_env(names: &[&str]) -> (&'static str, Value) {
    let names = names.iter().map(|n| Value::String((*n).to_owned()));
    ("pass_env", Value::List(names.collect()))
}

/// The fake prints its real environment, so a CA variable in the recorded run
/// would be in `runner.json`.
async fn neither_a_ca_nor_its_absence_changes_the_key_or_runner_json(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let host_values = [
        ("NIX_SSL_CERT_FILE", "/host/nix.pem"),
        ("SSL_CERT_FILE", "/host/ssl.pem"),
        ("SSL_CERT_DIR", "/host/certs"),
        ("CURL_CA_BUNDLE", "/host/curl.pem"),
    ];
    let bundle = |path| noted(&[("NIX_SSL_CERT_FILE", path), ("SSL_CERT_FILE", path)]);
    for mode in [mode("wrap"), mode("session")] {
        let config = [mode];
        let plain = ran(format, dir.path(), &[], None, &config, "env -0").await;
        let recorded = noted(&[]);
        assert_eq!(plain.runs, [&*recorded], "one run without any CA");
        let runner_json = plain.runner_json.expect("run");

        let host_dir = [("SSL_CERT_DIR", "/host/certs")];
        let host_curl = [("CURL_CA_BUNDLE", "/host/curl.pem")];
        for (host, ca_bundle, first) in [
            (&[][..], Some("/a/cas.pem"), bundle("/a/cas.pem")),
            (&[], Some("/b/cas.pem"), bundle("/b/cas.pem")),
            (&host_values, None, noted(&host_values)),
            (&host_dir, None, noted(&host_dir)),
            (&host_curl, None, noted(&host_curl)),
            (&host_values, Some("/a/cas.pem"), bundle("/a/cas.pem")),
        ] {
            let at = format!("{host:?} {ca_bundle:?}");
            let got = ran(format, dir.path(), host, ca_bundle, &config, "env -0").await;
            assert_eq!(got.hash, plain.hash, "{at}");
            assert_eq!(got.runner_json.expect("run"), runner_json, "{at}");
            assert_eq!(got.runs, [first, recorded.clone()], "{at}");
        }
    }
}

/// A `devenv` that can download only with the CAs, and needs no download when
/// the store has everything.
async fn the_first_run_downloads_what_the_recorded_run_uses(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let downloaded = dir.path().join("downloaded");
    let body = format!(
        "if [ -n \"${{NIX_SSL_CERT_FILE-}}\" ]; then touch '{0}'; fi\n\
         [ -e '{0}' ] || {{ echo 'SSL peer certificate was not OK' >&2; exit 1; }}\n\
         env -0",
        downloaded.display()
    );
    let without = ran(format, dir.path(), &[], None, &[], &body).await;
    without.runner_json.expect_err("nothing can be downloaded");
    let with = ran(format, dir.path(), &[], Some("/a/cas.pem"), &[], &body).await;
    with.runner_json.expect("run");
    assert_eq!(with.runs.len(), 2);
}

/// The failure of the first run is the failure of the target, in the same words
/// as on a machine without CAs, and there is no second run.
async fn a_failed_first_run_fails_the_target_as_a_single_run_does(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let alone = ran(format, dir.path(), &[], None, &[], "exit 3").await;
    let first = ran(format, dir.path(), &[], Some("/a/cas.pem"), &[], "exit 3").await;
    let message = |ran: Ran| format!("{:#}", ran.runner_json.expect_err("the shell fails"));
    assert_eq!(first.runs.len(), 1);
    assert_eq!(message(first), message(alone));
}

/// Without the reason, a failure that only a machine with CAs has looks like a
/// broken `devenv.nix`.
async fn a_failed_recorded_run_says_that_it_has_no_cas_on_purpose(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let body = "[ -n \"${SSL_CERT_FILE-}\" ] || exit 3";
    let got = ran(format, dir.path(), &[], Some("/a/cas.pem"), &[], body).await;
    assert_eq!(got.runs.len(), 2);
    let message = format!("{:#}", got.runner_json.expect_err("the second run fails"));
    assert!(message.contains(RECORDED_RUN_WHY), "{message}");
    assert!(message.contains("shell` failed in"), "{message}");
}

/// The keys under an older heph do not change: a CA variable that the user names is
/// hashed and recorded, and both runs have it.
#[tokio::test(flavor = "multi_thread")]
async fn under_an_older_heph_a_ca_variable_in_pass_env_is_hashed() {
    let format = Format::Older;
    let dir = tempfile::tempdir().expect("tempdir");
    let config = [mode("wrap"), pass_env(&["PATH", "SSL_CERT_FILE"])];
    let host = [("SSL_CERT_FILE", "/host/ssl.pem")];
    let own = noted(&host);

    let one = ran(format, dir.path(), &host, None, &config, "env -0").await;
    assert_eq!(one.runs, [&*own], "nothing to add, so one run");
    let runner_json = one.runner_json.expect("run");
    assert!(runner_json.contains("/host/ssl.pem"), "{runner_json}");

    let other = [("SSL_CERT_FILE", "/other/ssl.pem")];
    let other = ran(format, dir.path(), &other, None, &config, "env -0").await;
    assert_ne!(other.hash, one.hash);

    let both = ran(
        format,
        dir.path(),
        &host,
        Some("/a/cas.pem"),
        &config,
        "env -0",
    )
    .await;
    let first = noted(&[("NIX_SSL_CERT_FILE", "/a/cas.pem"), host[0]]);
    assert_eq!(both.runs, [first, own]);
    assert_eq!(both.hash, one.hash);
    assert_eq!(both.runner_json.expect("run"), runner_json);
}

/// Rooting can download a path that the store does not hold as valid, so its
/// `nix` has the CAs too.
async fn the_nix_that_roots_gets_the_cas_and_returns_the_same(format: Format) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (body, _) = env_naming_store_paths(dir.path());
    fake_nix(dir.path());
    let (nix, real) = (dir.path().join("nix"), dir.path().join("nix-fake"));
    std::fs::rename(&nix, &real).expect("rename");
    let seen = dir.path().join("nix-cas");
    let run = format!("{}\nexec '{}' \"$@\"", note_cas(&seen), real.display());
    script(&nix, &run);

    let without = ran(format, dir.path(), &[], None, &[], &body).await;
    let with = ran(format, dir.path(), &[], Some("/a/cas.pem"), &[], &body).await;
    let bundle = [
        ("NIX_SSL_CERT_FILE", "/a/cas.pem"),
        ("SSL_CERT_FILE", "/a/cas.pem"),
    ];
    assert_eq!(lines(&seen), [noted(&[]), noted(&bundle)]);
    let without = without.runner_json.expect("run");
    assert_eq!(with.runner_json.expect("run"), without);
}

/// A timeout cancels the same token, so this holds for a timeout too.
async fn a_cancel_ends_either_run(format: Format) {
    for (hangs_if, runs_by_then) in [("-n", 1), ("-z", 2)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let runs = dir.path().join("runs");
        let note = note_cas(&runs);
        let body =
            format!("{note}\nif [ {hangs_if} \"${{SSL_CERT_FILE-}}\" ]; then exec sleep 60; fi");
        let driver = fake(format, dir.path(), &body);
        let def = parse_config(&driver, "//pkg:env", []).await;
        let ctoken = StdCancellationToken::new();
        // On its own task: the run blocks the one that it is on.
        let cancel = tokio::spawn({
            let (ctoken, runs) = (ctoken.clone(), runs.clone());
            async move {
                while lines(&runs).len() < runs_by_then {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                ctoken.cancel();
            }
        });
        let bundle = Some(Path::new("/a/cas.pem"));
        let run = run_with_cas(&driver, dir.path(), true, &def, bundle, &ctoken);
        let limit = std::time::Duration::from_secs(40);
        let (res, ..) = tokio::time::timeout(limit, run).await.expect("it ends");
        cancel.await.expect("the canceller");
        let message = format!("{:#}", res.err().expect("the run is cancelled"));
        assert!(!message.contains(RECORDED_RUN_WHY), "{message}");
        assert_eq!(lines(&runs).len(), runs_by_then);
    }
}
