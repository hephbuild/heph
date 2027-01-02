//! `gh.app_token` against [`FakeGitHub`], and its BUILD function.

use super::fake::{APP_ID, FakeGitHub, Settings};
use super::*;
use hplugin::credential::declare::testing::{call, canonical};
use hplugin::credential::source::{CommandOutput, CommandRequest, EnvLookup};
use plugin_testkit::same;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

const VAR: &str = "GH_APP_PRIVATE_KEY";

/// A context whose environment is `VAR` alone, when set.
struct Ctx(Option<String>);

#[async_trait::async_trait]
impl SourceContext for Ctx {
    fn root(&self) -> &Path {
        Path::new("/ws")
    }
    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        let key = self.0.clone();
        Arc::new(move |name: &str| key.clone().filter(|_| name == VAR))
    }
    fn kinds(&self) -> &[MaterialKindDecl] {
        &[]
    }
    async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
        anyhow::bail!("this source runs no program")
    }
    async fn run_command(&self, _: CommandRequest) -> anyhow::Result<CommandOutput> {
        anyhow::bail!("this source runs no program")
    }
}

/// A config for the app on `gh`, with `extra` over it.
fn config(gh: &FakeGitHub, extra: serde_json::Value) -> serde_json::Value {
    let mut cfg = json!({
        "app_id": APP_ID,
        "private_key_env": VAR,
        "owner": "acme",
        "api_url": gh.base,
    });
    for (k, v) in extra.as_object().expect("a dict") {
        cfg[k] = v.clone();
    }
    cfg
}

async fn acquire_with(pem: String, cfg: &serde_json::Value) -> anyhow::Result<Material> {
    acquire_from(&AppTokenSource, pem, cfg).await
}

async fn acquire_from(
    source: &dyn CredentialSource,
    pem: String,
    cfg: &serde_json::Value,
) -> anyhow::Result<Material> {
    match source.acquire(&Ctx(Some(pem)), cfg).await? {
        Acquired::Material(m) => Ok(m),
        Acquired::NeedsLogin { .. } => anyhow::bail!("an app never signs in"),
    }
}

/// The failure of an acquire with `extra`, checked to hold no secret in any
/// rendering.
async fn refusal(gh: &FakeGitHub, pem: String, extra: serde_json::Value) -> String {
    let err = acquire_with(pem, &config(gh, extra))
        .await
        .expect_err("must be refused");
    let text = format!("{err:#}\n{err:?}");
    assert_eq!(gh.leak_in(&text), None, "{text}");
    text
}

fn assert_says(text: &str, wants: &[&str]) {
    for want in wants {
        assert!(text.contains(want), "no {want:?} in: {text}");
    }
}

/// The signed JWT is one the API verifies, the scope is sent as declared, and
/// the token arrives with GitHub's expiry, marked as derived from the
/// environment, so the host never writes it to disk.
#[tokio::test]
async fn a_scoped_token_is_minted_with_githubs_expiry() {
    let gh = FakeGitHub::start();
    let cfg = config(
        &gh,
        json!({"repositories": ["private-tool"], "permissions": {"contents": "read"}}),
    );
    let before = unix_now();
    let m = acquire_with(gh.pem(), &cfg).await.expect("mint");
    assert_eq!(
        m.fields,
        BTreeMap::from([("token".into(), gh.tokens()[0].clone())])
    );
    let expires = m.expires_at.expect("an expiry");
    assert!(
        (before + 3595..=unix_now() + 3600).contains(&expires),
        "{expires}"
    );
    assert!(m.env_digest.is_some());

    assert_eq!(
        gh.lines(),
        [
            "GET /orgs/acme/installation",
            "POST /app/installations/42/access_tokens"
        ]
    );
    let sent: serde_json::Value = serde_json::from_str(&gh.requests()[1].body).expect("json");
    assert_eq!(
        sent,
        json!({"repositories": ["private-tool"], "permissions": {"contents": "read"}})
    );
    assert_eq!(gh.leak_in(&format!("{m:?}")), None);
}

/// A user's installation is found after the organization lookup misses, and
/// an undeclared scope is left out of the request rather than sent empty.
#[tokio::test]
async fn a_users_installation_is_found_and_no_scope_is_sent() {
    let gh = FakeGitHub::with(Settings {
        owner_is_user: true,
        ..Settings::default()
    });
    acquire_with(gh.pem(), &config(&gh, json!({})))
        .await
        .expect("mint");
    assert_eq!(
        gh.lines(),
        [
            "GET /orgs/acme/installation",
            "GET /users/acme/installation",
            "POST /app/installations/42/access_tokens"
        ]
    );
    assert_eq!(gh.requests()[2].body, "{}");
}

/// PKCS#1 and PKCS#8, line breaks written out, and CRLF: one key, so one
/// digest, which another app's key does not share.
#[tokio::test]
async fn a_key_is_read_in_every_form_it_is_stored_in() {
    let gh = FakeGitHub::start();
    let cfg = config(&gh, json!({}));
    let mut digests = BTreeSet::new();
    for pem in [
        gh.pem(),
        gh.pkcs8_pem(),
        gh.pem().replace('\n', "\\n"),
        gh.pem().replace('\n', "\r\n"),
        format!("\n{}\n", gh.pem().trim_end()),
    ] {
        let m = acquire_with(pem, &cfg).await.expect("mint");
        digests.insert(m.env_digest.expect("a digest"));
    }
    assert_eq!(digests.len(), 1);
    let other = FakeGitHub::start();
    let m = acquire_with(other.pem(), &config(&other, json!({})))
        .await
        .expect("mint");
    assert!(!digests.contains(&m.env_digest.expect("a digest")));
}

/// A key that cannot sign is refused before any request, naming the variable
/// and quoting nothing of what it holds.
#[tokio::test]
async fn a_bad_key_is_refused_naming_its_variable() {
    let gh = FakeGitHub::start();
    let pem = gh.pem();
    let line = pem.lines().nth(3).expect("a line").to_string();
    let cut: String = pem
        .lines()
        .filter(|l| *l != line)
        .map(|l| format!("{l}\n"))
        .collect();
    let ec = pem.replace("RSA PRIVATE", "EC PRIVATE");
    let headless: String = pem.lines().skip(1).map(|l| format!("{l}\n")).collect();
    let unended = pem.replace("-----END RSA PRIVATE KEY-----", "");
    let one_line = pem.replace('\n', " ");
    let garbled = pem.replace(&line, "!!not base64!!");
    for (what, pem, want) in [
        ("not a PEM", "hunter2-hunter2".to_string(), "holds no PEM"),
        ("no BEGIN line", headless, "holds no PEM"),
        ("no END line", unended, "holds no PEM"),
        ("line breaks lost", one_line, "holds no PEM"),
        ("not base64", garbled, "holds no PEM"),
        ("a line missing", cut, "does not decode as an RSA key"),
        ("another key type", ec, "not RSA"),
    ] {
        let text = refusal(&gh, pem, json!({})).await;
        assert_says(&text, &[VAR, want]);
        assert!(!text.contains("hunter2"), "{what}: {text}");
    }
    assert_eq!(gh.lines(), Vec::<String>::new());
}

/// Another app's key, or another id for the key: GitHub refuses the JWT.
#[tokio::test]
async fn a_key_of_another_app_is_refused() {
    let gh = FakeGitHub::start();
    let other = FakeGitHub::start();
    let text = refusal(&gh, other.pem(), json!({})).await;
    assert_eq!(other.leak_in(&text), None);
    assert_says(&text, &["401", VAR, APP_ID, "clock"]);
    let text = refusal(&gh, gh.pem(), json!({"app_id": "999"})).await;
    assert_says(&text, &["401", "`999`"]);
}

#[tokio::test]
async fn an_app_not_installed_on_the_owner_says_so() {
    let gh = FakeGitHub::start();
    let text = refusal(&gh, gh.pem(), json!({"owner": "globex"})).await;
    assert_says(&text, &["GitHub App `123456` is not installed on `globex`"]);
    gh.set(|s| s.suspended = true);
    let text = refusal(&gh, gh.pem(), json!({})).await;
    assert_says(&text, &["`acme` is suspended"]);
}

/// GitHub answers one 422 for both; the message says which it was, and for a
/// permission what the installation does grant.
#[tokio::test]
async fn a_scope_the_installation_lacks_is_named() {
    let gh = FakeGitHub::start();
    let ask = json!({
        "repositories": ["private-tool"],
        "permissions": {"contents": "write", "issues": "read", "metadata": "read"},
    });
    let text = refusal(&gh, gh.pem(), ask).await;
    assert_says(
        &text,
        &[
            "`contents: write` (it grants `read`)",
            "`issues: read` (it grants none; check the name too)",
            "422",
        ],
    );
    assert!(!text.contains("`metadata"), "{text}");

    let ask = json!({
        "repositories": ["private-tool", "secret-plans"],
        "permissions": {"contents": "read"},
    });
    let text = refusal(&gh, gh.pem(), ask).await;
    assert_says(
        &text,
        &["no access to at least one", "`secret-plans`", "422"],
    );
}

/// An answer that is not a token is an error, never material without an
/// expiry; a redirect is not followed; no body reaches a message.
#[tokio::test]
async fn an_unexpected_answer_is_refused_without_its_body() {
    let gh = FakeGitHub::start();
    for (status, want) in [
        ("500 Internal Server Error", "answered 500"),
        ("403 Forbidden", "answered 403"),
        ("302 Found", "redirects are not followed"),
        ("200 OK", "a body that is not GitHub's"),
    ] {
        gh.set(|s| s.every = Some(status));
        assert_says(&refusal(&gh, gh.pem(), json!({})).await, &[want]);
    }
    gh.set(|s| s.every = None);
    for (body, want) in [
        (r#"{"token": "ghs_x"}"#, "not GitHub's"),
        (r#"{"token": "ghs_x", "expires_at": "soon"}"#, "no expiry"),
        (
            r#"{"token": "", "expires_at": "2099-01-01T00:00:00Z"}"#,
            "no token",
        ),
        (r#"{"token": ["ghs_x"], "expires_at": ""}"#, "not GitHub's"),
    ] {
        gh.set(|s| s.mint_body = Some(body.to_string()));
        let text = refusal(&gh, gh.pem(), json!({})).await;
        assert_says(&text, &[want]);
        assert!(!text.contains("ghs_x"), "{text}");
    }
}

/// A token scoped to many repositories comes with every one's full object:
/// past the 256 KiB an `auth.http` source reads, and still read.
#[tokio::test]
async fn a_token_response_listing_many_repositories_is_read() {
    let gh = FakeGitHub::start();
    let pad = "x".repeat(1024 * 1024);
    let body =
        json!({"token": "ghs_x", "expires_at": "2099-01-01T00:00:00Z", "repositories": [pad]});
    gh.set(|s| s.mint_body = Some(body.to_string()));
    let m = acquire_with(gh.pem(), &config(&gh, json!({})))
        .await
        .expect("mint");
    assert_eq!(m.fields["token"], "ghs_x");
    gh.set(|s| s.mint_body = Some("x".repeat(9 * 1024 * 1024)));
    assert_says(&refusal(&gh, gh.pem(), json!({})).await, &["more than"]);
}

#[tokio::test]
async fn a_server_that_is_not_there_is_named() {
    let gone = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("a free port");
    let gh = FakeGitHub::start();
    let api = format!("http://{gone}");
    let text = refusal(&gh, gh.pem(), json!({"api_url": api})).await;
    assert_says(
        &text,
        &[&format!("GET {api}/orgs/acme/installation failed")],
    );
}

/// The probe asks only whether the variable is set.
#[tokio::test]
async fn the_probe_skips_where_the_variable_is_unset() {
    let gh = FakeGitHub::start();
    let cfg = config(&gh, json!({}));
    let probe = async |v: Option<&str>| {
        AppTokenSource
            .probe(&Ctx(v.map(str::to_owned)), &cfg)
            .await
            .expect("probe")
    };
    assert_eq!(
        probe(None).await,
        ProbeOutcome::skip("GH_APP_PRIVATE_KEY unset")
    );
    assert_eq!(probe(Some("anything")).await, ProbeOutcome::Applies);
    assert_eq!(gh.lines(), Vec::<String>::new());
}

/// Over the plugin interface the source is the one it is in the plugin: what it
/// yields, when it applies, what it mints, and every refusal, none of which
/// holds a secret in any rendering.
#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_plugins_source_is_the_plugins() {
    let gh = FakeGitHub::start();
    let loaded = crate::linked_tests::linked();
    let [there] = &loaded.sources[..] else {
        panic!("{loaded:?}");
    };
    assert_eq!(there.name(), NAME);
    assert!(there.sign_in().is_none(), "an app never signs in");

    let cfg = config(&gh, json!({"repositories": ["private-tool"]}));
    for cfg in [&cfg, &config(&gh, json!({"owner": "a/b"}))] {
        same::result(
            AppTokenSource.yields(cfg, &[]).await,
            there.yields(cfg, &[]).await,
        );
    }
    for key in [None, Some("anything".to_owned())] {
        let ctx = Ctx(key);
        same::result(
            AppTokenSource.probe(&ctx, &cfg).await,
            there.probe(&ctx, &cfg).await,
        );
    }

    let here = acquire_with(gh.pem(), &cfg).await.expect("mint");
    let minted = acquire_from(&**there, gh.pem(), &cfg).await.expect("mint");
    assert_eq!(minted.fields[TOKEN], gh.tokens()[1]);
    // What keeps it out of heph's store, and tells one key from another.
    assert!(minted.env_digest.is_some());
    assert_eq!(minted.env_digest, here.env_digest);
    let expires = minted.expires_at.expect("an expiry");
    assert!(expires.abs_diff(unix_now() + 3600) < 60, "{expires}");
    assert_eq!(gh.leak_in(&format!("{minted:?}")), None);

    let short = gh.pem().replace("-----END", "");
    for (pem, extra) in [
        (short, json!({})),
        ("hunter2".to_owned(), json!({})),
        (gh.pem(), json!({"app_id": "999"})),
        (gh.pem(), json!({"owner": "globex"})),
        (gh.pem(), json!({"repositories": ["nope"]})),
        (gh.pem(), json!({"permissions": {"contents": "admin"}})),
    ] {
        let here = refusal(&gh, pem.clone(), extra.clone()).await;
        let refused = acquire_from(&**there, pem, &config(&gh, extra)).await;
        let refused = refused.expect_err(&here);
        let text = format!("{refused:#}\n{refused:?}");
        assert_eq!(gh.leak_in(&text), None, "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        let first = here.lines().next().expect("a message");
        assert!(text.contains(first), "{text}\nis not\n{first}");
    }
}

/// The git helper answers with the token and its expiry, so git asks again
/// once it passes.
#[tokio::test]
async fn the_git_helper_presents_the_token_and_its_expiry() {
    let gh = FakeGitHub::start();
    let material = acquire_with(gh.pem(), &config(&gh, json!({})))
        .await
        .expect("mint");
    let expires = material.expires_at.expect("an expiry");
    let out = hplugin::credential::kit::testing::respond(
        &crate::credential::Git,
        &material,
        "protocol=https\nhost=github.com\n\n",
        Some(json!({"hosts": ["github.com"]})),
    )
    .expect("respond");
    let token = &gh.tokens()[0];
    assert_says(
        &String::from_utf8(out).expect("utf8"),
        &[
            "username=x-access-token\n",
            &format!("password={token}\n"),
            &format!("password_expiry_utc={expires}\n"),
        ],
    );
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn declare(extra: &[(&str, Value)]) -> anyhow::Result<serde_json::Value> {
    let mut named = vec![
        ("app_id", s(APP_ID)),
        ("private_key_env", s(VAR)),
        ("owner", s("acme")),
    ];
    for (k, v) in extra {
        named.retain(|(name, _)| name != k);
        named.push((k, v.clone()));
    }
    call(&function("gh"), &named).map(|v| canonical(&v))
}

/// What the function declares, and that the source reads it back: scope
/// sorted, so its order in the BUILD file is not another declaration.
#[tokio::test]
async fn the_function_declares_the_component_source() {
    let mut got = declare(&[]).expect("call");
    let hint = got["hint"].take();
    assert_says(hint.as_str().expect("a hint"), &[VAR, "when"]);
    let minimal = json!({
        "app_id": APP_ID, "private_key_env": VAR, "owner": "acme",
        "api_url": "https://api.github.com",
    });
    assert_eq!(
        got,
        json!({"kind": "gh.app_token", "config": minimal, "hint": null})
    );

    let got = declare(&[
        ("repositories", Value::List(vec![s("b"), s("a"), s("b")])),
        (
            "permissions",
            Value::Map([("contents".to_string(), s("read"))].into()),
        ),
        ("api_url", s("https://ghe.acme.com/api/v3/")),
        ("when", s("ci")),
        ("hint", s("ask ops")),
    ])
    .expect("call");
    assert_eq!(
        got,
        json!({
            "kind": "gh.app_token", "when": "ci", "hint": "ask ops",
            "config": {
                "app_id": APP_ID, "private_key_env": VAR, "owner": "acme",
                "repositories": ["a", "b"], "permissions": {"contents": "read"},
                "api_url": "https://ghe.acme.com/api/v3",
            },
        })
    );
    let yields = AppTokenSource.yields(&got["config"], &[]).await;
    let yields = yields.expect("yields");
    assert_eq!(yields, Yield::Fields(BTreeSet::from(["token".to_string()])));
}

/// A bad argument is refused where it was written, naming it. The key pasted
/// where its variable's name goes is not repeated.
#[test]
fn the_function_refuses_a_bad_argument() {
    let map = |k: &str, v: &str| Value::Map([(k.to_string(), s(v))].into());
    for (arg, value, want) in [
        ("app_id", s(""), "must not be empty"),
        ("app_id", s("12/34"), "client id"),
        (
            "private_key_env",
            s("-----BEGIN hunter2"),
            "never the key itself",
        ),
        ("private_key_env", s("1KEY"), "never the key itself"),
        ("owner", s("acme/private-tool"), "organization or user"),
        ("owner", s(".."), "organization or user"),
        ("repositories", s("acme/private-tool"), "name alone"),
        (
            "repositories",
            Value::List(vec![]),
            "leave it out for every repository",
        ),
        (
            "permissions",
            Value::Map([].into()),
            "leave it out for every permission",
        ),
        (
            "permissions",
            map("contents", "none"),
            "`read`, `write` or `admin`",
        ),
        ("permissions", map("Pull Requests", "read"), "API name"),
        ("api_url", s("api.github.com"), "https://"),
        ("api_url", s("http://ghe.acme.com/api/v3"), "must be https"),
        ("api_url", s("http://127.0.0.1.acme.com"), "must be https"),
    ] {
        let err = declare(&[(arg, value.clone())]).expect_err(arg);
        let text = format!("{err:#}");
        assert_says(&text, &["heph.gh.app_token", &format!("`{arg}`"), want]);
        assert!(!text.contains("hunter2"), "{text}");
    }
    for ok in [
        "http://127.0.0.1:80",
        "http://[::1]:80",
        "http://localhost/api",
    ] {
        declare(&[("api_url", s(ok))]).expect(ok);
    }
}

/// A hand-written dict takes the function's checks.
#[tokio::test]
async fn a_hand_written_config_is_checked() {
    let gh = FakeGitHub::start();
    for (extra, want) in [
        (json!({"owner": "a/b"}), "`owner`"),
        (json!({"permissions": {"contents": "all"}}), "all"),
        (json!({"private_key": "x"}), "private_key"),
        (
            json!({"repositories": []}),
            "`repositories` must not be empty",
        ),
        (
            json!({"permissions": {}}),
            "`permissions` must not be empty",
        ),
    ] {
        let err = AppTokenSource
            .yields(&config(&gh, extra), &[])
            .await
            .expect_err(want);
        assert_says(&format!("{err:#}"), &["`app_token`", want]);
    }
}

/// A 422 the installation's permissions do not explain names both things it
/// can be, and only the one that was asked for; a 403 says what refuses a
/// request that is signed right.
#[tokio::test]
async fn a_refusal_the_installation_does_not_explain_says_what_to_check() {
    let gh = FakeGitHub::start();
    // GitHub knows no `workflows: read`: the installation's `write` covers it,
    // so only the 422 says so.
    gh.set(|s| {
        s.granted.push(("workflows".into(), "write".into()));
        s.mint_status = Some("422 Unprocessable Entity");
    });
    let level = json!({"permissions": {"workflows": "read"}});
    let text = refusal(&gh, gh.pem(), level.clone()).await;
    assert_says(&text, &["a level in `permissions`", "422"]);
    assert!(!text.contains("`repositories`"), "{text}");

    let mut both = level;
    both["repositories"] = json!(["private-tool"]);
    let text = refusal(&gh, gh.pem(), both).await;
    assert_says(&text, &["`private-tool`", "a level in `permissions`"]);

    gh.set(|s| s.mint_status = Some("403 Forbidden"));
    let text = refusal(&gh, gh.pem(), json!({})).await;
    assert_says(&text, &["access_tokens answered 403", "IP allow list"]);
}

/// A 404, a 401 and a redirect may be another server's answer, so each says
/// how a GitHub Enterprise Server's `api_url` is written, unless it is.
#[test]
fn an_api_url_that_may_be_wrong_is_pointed_at() {
    let hint = |api_url: &str| {
        let cfg =
            json!({"app_id": "1", "private_key_env": VAR, "owner": "acme", "api_url": api_url});
        AppToken::from_config(&cfg).expect("config").server_hint()
    };
    assert_says(
        hint("https://api.github.com"),
        &["set `api_url`", "/api/v3"],
    );
    assert_says(
        hint("https://github.acme.com"),
        &["`api_url` is", "/api/v3"],
    );
    assert_eq!(hint("https://github.acme.com/api/v3"), "");
}

#[tokio::test]
async fn a_wrong_server_is_among_what_to_check() {
    let gh = FakeGitHub::start();
    let text = refusal(&gh, gh.pem(), json!({"owner": "globex"})).await;
    assert_says(&text, &["is not installed on `globex`", "/api/v3"]);
}

/// A server that never answers, and one that answers a byte at a time, are
/// both given up on.
#[test]
fn a_server_that_stalls_is_given_up_on() {
    use std::io::{Read as _, Write as _};
    for trickle in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0; 4096];
            assert!(sock.read(&mut buf).is_ok(), "the request");
            if trickle {
                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n")
                    .expect("the head");
            }
            // Until the client hangs up.
            while !trickle || sock.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
                if !trickle && sock.read(&mut buf).is_ok_and(|n| n == 0) {
                    break;
                }
            }
        });
        let cfg = AppToken::from_config(&json!({
            "app_id": APP_ID, "private_key_env": VAR, "owner": "acme", "api_url": base,
        }))
        .expect("config");
        let api = Api::new(&cfg, "jwt".into(), Duration::from_millis(300)).expect("client");
        let started = std::time::Instant::now();
        let err = api.installation().err().expect("must give up");
        assert_says(&format!("{err:#}"), &["did not answer within"]);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "trickle={trickle}: {:?}",
            started.elapsed()
        );
    }
}

/// Nothing logged by a mint or a refusal, down to the HTTP client's TRACE,
/// holds the key, a JWT or a token.
#[tokio::test]
async fn no_log_line_holds_a_secret() {
    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    // While one dispatcher exists, tracing asks the thread that first reaches
    // a callsite, a parallel test's without a subscriber included, and caches
    // its "no" for every thread. With two it asks them both.
    let _second = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish(),
    );
    let _subscriber = hcore::blocking::set_default(&tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    ));
    let gh = FakeGitHub::start();
    acquire_with(gh.pem(), &config(&gh, json!({})))
        .await
        .expect("mint");
    refusal(&gh, gh.pem(), json!({"repositories": ["nope"]})).await;
    let text = String::from_utf8_lossy(&log.0.lock().expect("log")).into_owned();
    // The subscriber did follow the request onto its blocking thread.
    assert_says(&text, &["minted a GitHub App installation token"]);
    assert_eq!(gh.leak_in(&text), None, "{text}");
}

#[test]
fn the_apps_client_trusts_a_ca_that_only_a_variable_names() {
    let test = concat!(
        module_path!(),
        "::the_apps_client_trusts_a_ca_that_only_a_variable_names"
    );
    tls_testkit::check_ca_variable(test, |server| {
        let cfg = json!({
            "app_id": APP_ID,
            "private_key_env": VAR,
            "owner": "acme",
            "api_url": format!("https://{server}"),
        });
        let cfg = AppToken::from_config(&cfg).expect("config");
        let api = Api::new(&cfg, "jwt".into(), REQUEST_TIMEOUT).expect("client");
        // The server is not GitHub, so its answer is no installation.
        eprintln!("{:?}", api.installation().err());
    })
    .expect("trusted");
}

/// The source runs no command to hand a credential to, so `credentials` is
/// refused rather than ignored: written, it reads as where the key comes from.
#[test]
fn credentials_are_refused_since_nothing_would_use_them() {
    let creds = Value::List(vec![s("//auth:aws")]);
    let err = declare(&[("credentials", creds)]).expect_err("nothing uses them");
    assert_says(
        &format!("{err:#}"),
        &["unknown keyword argument `credentials`"],
    );
}
