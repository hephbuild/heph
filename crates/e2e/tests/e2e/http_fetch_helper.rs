//! `http_fetch` with a credential that answers each request, through the real
//! engine. The tests cover the presenter's answer, what is redacted, and what
//! happens when a credential is made for another use.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, artifact_string};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use hplugin::credential::kit::{HttpHelperRequest, http_helper_answer, http_helper_refusal};
use hplugin::credential::{
    CredentialPresenter, PresentRequest, PresenterDecl, Rendered, RespondRequest,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use std::io::{Read as _, Write as _};
use std::sync::Arc;
use tokio::io::AsyncWriteExt as _;

const TOKEN: &str = "bearer-e2e-token";

/// Starts a loopback server and returns its `host:port`. `respond` gets the head
/// of each request, and returns the status line and the body.
fn serve(respond: impl Fn(&str) -> (String, &'static str) + Send + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let host = listener.local_addr().expect("addr").to_string();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
            let (line, body) = respond(&head);
            let resp = format!(
                "HTTP/1.1 {line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(sock.write_all(resp.as_bytes()));
        }
    });
    host
}

/// `heph.http_fetch.bearer` sends the token to a server that wants it. The same
/// url fails without the credential, and with one that does not list the host.
#[tokio::test]
async fn bearer_credential_authenticates_a_fetch() -> anyhow::Result<()> {
    let host = serve(|head| {
        let want = format!("Bearer {TOKEN}");
        let sent = head.lines().any(|l| {
            l.split_once(':')
                .is_some_and(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.trim() == want)
        });
        if sent {
            ("200 OK".to_string(), "private")
        } else {
            ("401 Unauthorized".to_string(), "")
        }
    });
    let ws = Workspace::new();
    let source = format!(
        r#"sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{TOKEN}\"}}'"],
           fields = {{"token": "token"}})]"#
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential", {source},
       present = heph.http_fetch.bearer(["{host}"]))
target(name = "elsewhere", driver = "auth.credential", {source},
       present = heph.http_fetch.bearer(["files.example"]))
"#
        ),
    );
    ws.write_build_file(
        "dl",
        &format!(
            r#"
target(name = "f", driver = "http_fetch", url = "http://{host}/tool",
       credentials = ["//auth:t"], cache = False)
target(name = "anonymous", driver = "http_fetch", url = "http://{host}/tool", cache = False)
target(name = "uncovered", driver = "http_fetch", url = "http://{host}/tool",
       credentials = ["//auth:elsewhere"], cache = False)
"#
        ),
    );

    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");

    let failure = |addr: &'static str| {
        let ws = &ws;
        async move {
            match ws.run(addr).await {
                Ok(_) => panic!("{addr} must fail"),
                Err(e) => format!("{e:#}"),
            }
        }
    };
    let msg = failure("//dl:anonymous").await;
    assert!(
        msg.contains("answered HTTP 401")
            && msg.contains("Its `present` is")
            && msg.contains(&format!("`heph.http_fetch.bearer([\"{host}\"])`")),
        "{msg}"
    );
    let msg = failure("//dl:uncovered").await;
    assert!(
        msg.contains("credential //auth:elsewhere") && msg.contains("covers files.example, not"),
        "{msg}"
    );
    Ok(())
}

/// The value of the `Authorization` header in a request's head, or an empty
/// string.
fn authorization(head: &str) -> String {
    head.lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map_or_else(String::new, |(_, v)| v.trim().to_string())
}

/// The credential is in no cache key, and a cache hit does not need it. A hit
/// sends no request, and does not ask the source, which would fail by then.
#[tokio::test]
async fn a_warm_hit_needs_no_bearer_credential() -> anyhow::Result<()> {
    let (tx, seen) = std::sync::mpsc::channel();
    let host = serve(move |head| {
        drop(tx.send(authorization(head)));
        ("200 OK".to_string(), "private")
    });
    let ws = Workspace::new();
    ws.write_file("token.json", &format!(r#"{{"token": "{TOKEN}"}}"#));
    let token = ws.dir.path().join("token.json");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.file("{}", fields = {{"token": "token"}})],
       present = heph.http_fetch.bearer(["{host}"]))"#,
            token.display()
        ),
    );
    let fetch = |credentials: &str| {
        // The hash of `private`.
        let sha256 = "715dc8493c36579a5b116995100f635e3572fdf8703e708ef1a08d943b36774e";
        ws.write_build_file(
            "dl",
            &format!(
                r#"target(name = "f", driver = "http_fetch", url = "http://{host}/tool",
       sha256 = "{sha256}", {credentials})"#
            ),
        );
    };

    fetch(r#"credentials = ["//auth:t"]"#);
    let (body, key) = crate::common::run_drain_hashin(&ws.reopen()?, "//dl:f").await;
    assert_eq!(body, "private");
    assert_eq!(seen.try_recv()?, format!("Bearer {TOKEN}"));

    std::fs::remove_file(&token)?;
    let again = crate::common::run_drain_hashin(&ws.reopen()?, "//dl:f").await;
    assert_eq!(again, (body.clone(), key.clone()));
    // Without the credential, the target has the same key and hits too.
    fetch("");
    let without = crate::common::run_drain_hashin(&ws.reopen()?, "//dl:f").await;
    assert_eq!(without, (body, key));
    assert!(seen.try_recv().is_err(), "a hit sent a request");
    Ok(())
}

/// How many seconds the first token is valid in the tests that use [`lapsing`].
const LIFE: u64 = 6;

/// Starts a server that redirects `/start` to itself, but only after the token of
/// that request has lapsed. Returns its host, and the `Authorization` of each
/// request.
fn lapsing() -> (String, std::sync::mpsc::Receiver<String>) {
    let (tx, seen) = std::sync::mpsc::channel();
    let host = serve(move |head| {
        drop(tx.send(authorization(head)));
        if head.starts_with("GET /start ") {
            std::thread::sleep(std::time::Duration::from_secs(LIFE + 1));
            ("302 Found\r\nLocation: /next".to_string(), "")
        } else {
            ("200 OK".to_string(), "private")
        }
    });
    (host, seen)
}

/// The driver asks the helper again on each hop. So a token that lapsed after the
/// last hop is refreshed before it is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_that_lapses_between_two_hops_is_refreshed() -> anyhow::Result<()> {
    let (host, seen) = lapsing();
    let ws = Workspace::new();
    // The script counts its runs. `lapse-token-1` is valid for `LIFE` seconds,
    // and each later token for an hour.
    let runs = ws.dir.path().join("runs");
    let script = format!(
        "#!/bin/sh\necho x >> '{runs}'\nn=$(grep -c x '{runs}')\n\
         [ \"$n\" = 1 ] && life={LIFE} || life=3600\n\
         printf '{{\"token\":\"lapse-token-%s\",\"exp\":%s}}' \"$n\" \"$life\"\n",
        runs = runs.display()
    );
    ws.write_file("token.sh", &script);
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{}"], fields = {{"token": "token"}}, expires = "exp")],
       present = heph.http_fetch.bearer(["{host}"]))"#,
            ws.dir.path().join("token.sh").display()
        ),
    );
    ws.write_build_file(
        "dl",
        &format!(
            r#"target(name = "f", driver = "http_fetch", url = "http://{host}/start",
       credentials = ["//auth:t"], cache = False)"#
        ),
    );
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    assert_eq!(seen.recv()?, "Bearer lapse-token-1");
    assert_eq!(seen.recv()?, "Bearer lapse-token-2");
    Ok(())
}

/// When the source cannot refresh a lapsed token, the fetch fails and says why.
/// The driver does not send the lapsed token again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapsed_token_that_cannot_be_refreshed_fails_the_fetch() -> anyhow::Result<()> {
    let (host, seen) = lapsing();
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       run = "printf '{{\"token\":\"lapse-token\"}}' > cred.json")
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "{LIFE}s",
       present = heph.http_fetch.bearer(["{host}"]))
"#
        ),
    );
    ws.write_build_file(
        "dl",
        &format!(
            r#"target(name = "f", driver = "http_fetch", url = "http://{host}/start",
       credentials = ["//auth:t"], cache = False)"#
        ),
    );
    let Err(err) = ws.run("//dl:f").await else {
        panic!("a lapsed token must fail the fetch");
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains(&format!(
            "credential //auth:t: get the headers for GET http://{host}/next"
        )) && msg.contains("its source runs a target"),
        "{msg}"
    );
    assert_eq!(seen.try_iter().collect::<Vec<_>>(), ["Bearer lapse-token"]);
    Ok(())
}

/// How each signature of [`Signing`] begins. It is not in the material, so
/// scrubbing the material does not cover it.
const SIGNATURE: &str = "derived-signature-0123";

/// A presenter of a third-party plugin that signs each request. The signature
/// ends with the last part of the URL.
struct Signing;

#[async_trait::async_trait]
impl CredentialPresenter for Signing {
    fn name(&self) -> &str {
        "signing"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            responds: true,
            reads_request: true,
            ..PresenterDecl::default()
        }
    }

    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let request = HttpHelperRequest::parse(&req.stdin)?;
        let last = request.uri.rsplit('/').next().unwrap_or_default();
        http_helper_answer([("X-Signature", format!("{SIGNATURE}-{last}"))])
    }
}

/// A fetch with git's credential fails and says what to declare. So does a
/// command with a credential that only answers requests, both of a target and of
/// a credential's source. Such a command would run without the identity, or with
/// the developer's own session. The fetch sends no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_for_another_use_is_refused() -> anyhow::Result<()> {
    let (tx, seen) = std::sync::mpsc::channel();
    let host = serve(move |head| {
        drop(tx.send(head.to_string()));
        ("200 OK".to_string(), "private")
    });
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginhttp::Driver))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin("http_e2e", |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Signing)]))
        })
        .with_plugin("gh", |_| {
            Ok(heph::engine::PluginParts::default()
                .with_presenters(hplugin_gh::credential::presenters()))
        })
        .build()?;
    let credential = |name: &str, helper: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{TOKEN}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {helper}}})
"#
        )
    };
    ws.write_build_file(
        "auth",
        &[
            credential("git", r#"{"presenter": "gh.git", "hosts": ["127.0.0.1"]}"#),
            credential("download", r#"{"presenter": "http_e2e.signing"}"#),
            r#"target(name = "derived", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"derived-token\"}'"],
           fields = {"token": "token"}, credentials = ["//auth:download"])],
       present = {"env": {"DERIVED": "${token}"}})
"#
            .to_string(),
        ]
        .concat(),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "fetch", driver = "http_fetch", url = "http://{host}/tool?sig=s1gn3d",
       credentials = ["//auth:git"], cache = False)
target(name = "command", driver = "bash", run = ["true"], credentials = ["//auth:download"])
target(name = "derived", driver = "bash", run = ["true"], credentials = ["//auth:derived"])
"#
        ),
    );
    for (addr, wants) in [
        (
            "//app:fetch",
            [
                "credential //auth:git",
                "declare a second one with the same `sources`",
            ],
        ),
        (
            "//app:command",
            [
                "credential //auth:download only answers requests of a driver",
                "the presentation of the tool that this target runs",
            ],
        ),
        (
            "//app:derived",
            [
                "credential //auth:derived: the command of its source exec(sh) uses credential \
                 //auth:download, which only answers requests",
                "the presentation of the tool that this command runs",
            ],
        ),
    ] {
        let Err(err) = ws.run(addr).await else {
            panic!("{addr} must fail");
        };
        let msg = format!("{err:#}");
        for want in wants {
            assert!(msg.contains(want), "{addr}: want {want}: {msg}");
        }
        assert!(!msg.contains(TOKEN) && !msg.contains("s1gn3d"), "{msg}");
    }
    assert!(seen.try_recv().is_err(), "a request was sent");
    Ok(())
}

/// No log or event holds the signature, although it is not in the material. The
/// server puts it in the path of its redirect, and the failure quotes that path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn helper_answers_are_redacted() -> anyhow::Result<()> {
    let other = serve(|_| ("403 Forbidden".to_string(), ""));
    let host = serve(move |head| {
        let signature = head
            .lines()
            .find_map(|l| {
                l.split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("x-signature"))
            })
            .map_or("unsigned", |(_, v)| v.trim());
        (
            format!("302 Found\r\nLocation: http://{other}/at/{signature}"),
            "",
        )
    });
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginhttp::Driver))
        .with_plugin("signer_e2e", |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Signing)]))
        })
        .build()?;
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"signing-material\"}'"],
           fields = {"token": "token"})],
       present = {"helper": {"presenter": "signer_e2e.signing"}})"#,
    );
    ws.write_build_file(
        "dl",
        &format!(
            r#"target(name = "f", driver = "http_fetch", url = "http://{host}/tool",
       credentials = ["//auth:t"], cache = False)"#
        ),
    );

    let m = Matcher::Addr(parse_addr("//dl:f")?);
    let run = crate::run_json::run_json(&ws.engine, &m, &["--json"], None).await;
    assert!(run.res.is_err(), "//dl:f must fail");
    ws.engine.failure_slots().writes_drained().await;
    let entries = serde_json::to_string(&run.entries)?;
    assert!(
        entries.contains("/at/[redacted], which answered HTTP 403"),
        "the failure must quote the scrubbed url: {entries}"
    );
    let mut texts = vec![
        entries,
        run.report.clone(),
        crate::failure_secrets::inspect_json(&ws.engine, "//dl:f")?,
    ];
    for event in &run.events {
        texts.push(serde_json::to_string(event)?);
    }
    for text in texts {
        assert!(
            !text.contains(SIGNATURE),
            "this text holds the signature:\n{text}"
        );
    }
    Ok(())
}

/// How many URLs [`LogsAnswer`] asks for. Each one has its own signature.
const ASKED: usize = 40;

/// A driver that asks its credential for [`ASKED`] URLs, logs the first answer,
/// and then fails. Its targets are declared as those of `bash`.
struct LogsAnswer {
    bash: heph::pluginexec::Driver,
    /// Gets the log lines of the plugin.
    lines: tracing::Dispatch,
}

#[async_trait::async_trait]
impl ManagedDriver for LogsAnswer {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "logs_answer".to_string(),
        })
    }

    fn schema(&self) -> DriverSchema {
        ManagedDriver::schema(&self.bash)
    }

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let helper = req
            .request
            .credentials
            .first()
            .and_then(|mount| mount.helper.as_ref())
            .context("the credential answers no request")?;
        let mut first = None;
        for i in 0..ASKED {
            let request = HttpHelperRequest::new(format!("https://files.example/{i}")).encode()?;
            let answer = helper.ask(None, request.as_bytes()).await?;
            first.get_or_insert(answer);
        }
        let line = format!(
            "the answer is {}\n",
            String::from_utf8(first.context("no answer")?)?
        );
        let log = req.request.stderr.context("the run has no log")?;
        log.write_all(line.as_bytes()).await?;
        log.flush().await?;
        // heph's side of the plugin interface calls this for each event of a
        // library. This plugin is not in a library, so nothing forwards its
        // events.
        hcore::blocking::with_default(&self.lines, || {
            hplugin_runtime::logs::emit(tracing::Level::INFO, "signer_e2e", line.trim_end());
        });
        anyhow::bail!("the answer is in the log")
    }
}

/// The driver of a loaded plugin gets the answers of a credential. Neither the
/// run's log nor a log line of the plugin holds the signature of the first one,
/// however many answers follow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loaded_drivers_logs_are_redacted_of_every_answer() -> anyhow::Result<()> {
    let lines = crate::resources::Captured::default();
    let writer = lines.clone();
    let dispatch: tracing::Dispatch = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish()
        .into();
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_plugin("signer_e2e", move |init| {
            let driver = LogsAnswer {
                bash: heph::pluginexec::Driver::new_bash().with_host_path(),
                lines: dispatch,
            };
            let parts = heph::engine::PluginParts::default()
                .with_managed_driver(Box::new(driver))
                .with_presenters(vec![Arc::new(Signing)]);
            plugin_testkit::over(init, parts)
        })
        .build()?;
    ws.write_build_file(
        "app",
        r#"target(name = "auth", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"signing-material\"}'"],
           fields = {"token": "token"})],
       present = {"helper": {"presenter": "signer_e2e.signing"}})
target(name = "use", driver = "signer_e2e.logs_answer", run = ["true"],
       credentials = [":auth"])"#,
    );
    let addr = parse_addr("//app:use")?;
    let Err(err) = ws.run("//app:use").await else {
        panic!("//app:use must fail");
    };
    let msg = format!("{err:#}");
    assert!(msg.contains("the answer is in the log"), "{msg}");
    ws.engine.failure_slots().writes_drained().await;
    let log = ws.engine.failure_slots().slot_dir(&addr).join("log.txt");
    let log = std::fs::read_to_string(&log).with_context(|| format!("read {}", log.display()))?;
    let lines = lines.0.lock().expect("the captured lines").clone();
    let lines = String::from_utf8(lines)?;
    for (what, text) in [("the run's log", log), ("the plugin's log line", lines)] {
        assert!(
            text.contains(r#"the answer is {"headers":{"X-Signature":["[redacted]"]}}"#),
            "{what} must hold the scrubbed answer: {text}"
        );
        assert!(
            !text.contains(SIGNATURE),
            "{what} holds a signature: {text}"
        );
    }
    Ok(())
}

/// Why [`Refusing`] refuses.
const REFUSAL: &str = "this credential signs only for files.example";

/// A presenter for HTTP requests that authenticates no url of the tests.
struct Refusing;

#[async_trait::async_trait]
impl CredentialPresenter for Refusing {
    fn name(&self) -> &str {
        "refusing"
    }

    fn declaration(&self) -> PresenterDecl {
        Signing.declaration()
    }

    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    async fn respond(&self, _req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        http_helper_refusal(REFUSAL)
    }
}

/// The user reads why the presenter of a loaded plugin refuses a url. The advice
/// for a credential made for another tool would be wrong here. The fetch sends
/// no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_refusal_of_a_loaded_presenter_fails_the_fetch() -> anyhow::Result<()> {
    let (tx, seen) = std::sync::mpsc::channel();
    let host = serve(move |head| {
        drop(tx.send(head.to_string()));
        ("200 OK".to_string(), "private")
    });
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(heph::pluginhttp::Driver))
        .with_plugin("signer_e2e", |init| {
            let parts =
                heph::engine::PluginParts::default().with_presenters(vec![Arc::new(Refusing)]);
            plugin_testkit::over(init, parts)
        })
        .build()?;
    ws.write_build_file(
        "dl",
        &format!(
            r#"target(name = "auth", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"signing-material\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"helper": {{"presenter": "signer_e2e.refusing"}}}})
target(name = "f", driver = "http_fetch", url = "http://{host}/tool",
       credentials = [":auth"], cache = False)"#
        ),
    );
    let Err(err) = ws.run("//dl:f").await else {
        panic!("//dl:f must fail");
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains(REFUSAL) && msg.contains("credential //dl:auth"),
        "the error must name the credential and the reason: {msg}"
    );
    assert!(
        !msg.contains("made for another tool") && !msg.contains("declare a second one"),
        "the error must not advise another credential: {msg}"
    );
    assert!(seen.try_recv().is_err(), "a request was sent");
    Ok(())
}
