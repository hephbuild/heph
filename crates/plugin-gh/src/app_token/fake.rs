//! A loopback GitHub API for one app installed on one owner, for the tests of
//! [`gh.app_token`](super).
//!
//! It is as strict as GitHub where the source could be wrong: the JWT's
//! signature is verified against the app's public key and its claims against
//! this clock, and a repository answers only to a token it issued. And it is
//! worse than GitHub where the source must not leak: every error body echoes
//! the request's `Authorization` header.
#![expect(
    clippy::indexing_slicing,
    reason = "test fixture; reading a `serde_json::Value` by key never panics"
)]

use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{
    KeyPair as _, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use std::io::{BufRead as _, Read as _, Write as _};
use std::sync::{Arc, Mutex, MutexGuard};

/// The app's id.
pub const APP_ID: &str = "123456";
/// The one repository asset served, `tool.sh` of release `v1`.
pub const ASSET: &[u8] = b"#!/bin/sh\necho private\n";
/// The installation's id.
const INSTALLATION: u64 = 42;

/// What the API answers by, changed with [`FakeGitHub::set`].
#[derive(Debug, Clone)]
pub struct Settings {
    pub owner: String,
    /// The owner is a user, so `/orgs/…` does not know it.
    pub owner_is_user: bool,
    pub suspended: bool,
    /// Permission and level, as granted.
    pub granted: Vec<(String, String)>,
    /// Repositories the installation can access.
    pub repositories: Vec<String>,
    /// How long a token lives, in seconds.
    pub lifetime: i64,
    /// Answer every request with this status line and no `Location`.
    pub every: Option<&'static str>,
    /// Answer a mint with this body instead.
    pub mint_body: Option<String>,
    /// Answer a mint with this status instead.
    pub mint_status: Option<&'static str>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            owner: "acme".into(),
            owner_is_user: false,
            suspended: false,
            granted: vec![
                ("contents".into(), "read".into()),
                ("metadata".into(), "read".into()),
            ],
            repositories: vec!["private-tool".into(), "other".into()],
            lifetime: 3600,
            every: None,
            mint_body: None,
            mint_status: None,
        }
    }
}

/// One request served.
#[derive(Debug, Clone)]
pub struct Request {
    /// `GET /path`.
    pub line: String,
    pub authorization: String,
    pub body: String,
}

struct State {
    settings: Settings,
    requests: Vec<Request>,
    tokens: Vec<String>,
}

/// The server, until the process ends.
pub struct FakeGitHub {
    /// Its `api_url`.
    pub base: String,
    pkcs8: Vec<u8>,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// `der` as a PEM file labelled `label`.
fn pem(label: &str, der: &[u8]) -> String {
    let text = STANDARD.encode(der);
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

impl FakeGitHub {
    pub fn start() -> Self {
        Self::with(Settings::default())
    }

    pub fn with(settings: Settings) -> Self {
        let key = RsaKeyPair::generate(KeySize::Rsa2048).expect("generate an RSA key");
        let pkcs8 = AsDer::<Pkcs8V1Der<'_>>::as_der(&key)
            .expect("encode the key")
            .as_ref()
            .to_vec();
        let public = key.public_key().as_ref().to_vec();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let state = Arc::new(Mutex::new(State {
            settings,
            requests: Vec::new(),
            tokens: Vec::new(),
        }));
        let (served, api) = (Arc::clone(&state), base.clone());
        std::thread::spawn(move || {
            for mut sock in listener.incoming().flatten() {
                let Some(req) = read_request(&sock) else {
                    continue;
                };
                let (status, body) = {
                    let mut state = lock(&served);
                    let answer = answer(&mut state, &api, &public, &req);
                    state.requests.push(req);
                    answer
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                // The client may be gone. Its own test checks what it got.
                drop(sock.write_all(head.as_bytes()));
                drop(sock.write_all(&body));
            }
        });
        Self { base, pkcs8, state }
    }

    /// The app's key as GitHub hands it out: PKCS#1.
    pub fn pem(&self) -> String {
        // A 2048-bit key's PKCS#8 is its PKCS#1 behind a 26-byte header.
        pem(
            "RSA PRIVATE KEY",
            self.pkcs8.get(26..).expect("a PKCS#8 key"),
        )
    }

    /// The app's key as PKCS#8, which `openssl` converts it to.
    pub fn pkcs8_pem(&self) -> String {
        pem("PRIVATE KEY", &self.pkcs8)
    }

    pub fn set(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut lock(&self.state).settings);
    }

    pub fn requests(&self) -> Vec<Request> {
        lock(&self.state).requests.clone()
    }

    /// The request lines served, in order.
    pub fn lines(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.line).collect()
    }

    /// Every token issued, in order.
    pub fn tokens(&self) -> Vec<String> {
        lock(&self.state).tokens.clone()
    }

    /// The secret `text` holds, by name: a line of the key, a JWT it was sent,
    /// or a token it issued.
    pub fn leak_in(&self, text: &str) -> Option<&'static str> {
        let key = [self.pem(), self.pkcs8_pem()];
        let mut key_lines = key.iter().flat_map(|k| k.lines()).filter(|l| l.len() == 64);
        if key_lines.any(|l| text.contains(l)) {
            return Some("the private key");
        }
        if self.tokens().iter().any(|t| text.contains(t)) {
            return Some("a token");
        }
        self.requests()
            .iter()
            .filter_map(|r| r.authorization.split_once(' '))
            .any(|(_, sent)| text.contains(sent))
            .then_some("an Authorization header")
    }
}

fn read_request(sock: &std::net::TcpStream) -> Option<Request> {
    let mut reader = std::io::BufReader::new(sock.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let line = format!("{} {}", words.next()?, words.next()?);
    let (mut authorization, mut length) = (String::new(), 0);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let Some((name, value)) = header.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("authorization") {
            authorization = value.trim().to_string();
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        line,
        authorization,
        body: String::from_utf8(body).ok()?,
    })
}

type Response = (&'static str, Vec<u8>);

fn answer(state: &mut State, api: &str, public: &[u8], req: &Request) -> Response {
    // GitHub's shape, with the header a proxy's error page could echo.
    let error = |status| -> Response {
        let body = serde_json::json!({"message": status, "echo": req.authorization});
        (status, body.to_string().into_bytes())
    };
    let ok = |status, body: serde_json::Value| -> Response { (status, body.to_string().into()) };
    let set = &state.settings;
    if let Some(status) = set.every {
        return error(status);
    }
    let owner = &set.owner;
    if let Some(rest) = req.line.strip_prefix(&format!("GET /repos/{owner}/")) {
        let live = state.tokens.last().is_some_and(|t| {
            req.authorization == format!("Bearer {t}")
                || req.authorization
                    == format!("Basic {}", STANDARD.encode(format!("x-access-token:{t}")))
        });
        return match rest.split_once('/') {
            _ if !live => error("401 Unauthorized"),
            Some((repo, "releases/tags/v1")) => ok(
                "200 OK",
                serde_json::json!({"tag_name": "v1", "assets": [{
                    "name": "tool.sh",
                    "url": format!("{api}/repos/{owner}/{repo}/releases/assets/7"),
                }]}),
            ),
            Some((_, "releases/assets/7")) => ("200 OK", ASSET.to_vec()),
            _ => error("404 Not Found"),
        };
    }

    if !is_the_app(&req.authorization, public) {
        return error("401 Unauthorized");
    }
    let kind = if set.owner_is_user { "users" } else { "orgs" };
    if req.line == format!("GET /{kind}/{owner}/installation") {
        let granted: std::collections::BTreeMap<_, _> = set.granted.iter().cloned().collect();
        return ok(
            "200 OK",
            serde_json::json!({
                "id": INSTALLATION,
                "account": {"login": owner},
                "suspended_at": set.suspended.then_some("2026-01-01T00:00:00Z"),
                "permissions": granted,
            }),
        );
    }
    if req.line != format!("POST /app/installations/{INSTALLATION}/access_tokens") {
        return error("404 Not Found");
    }
    if let Some(status) = set.mint_status {
        return error(status);
    }
    let asked: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
    let rank = |level: &str| ["read", "write", "admin"].iter().position(|l| *l == level);
    let permitted = asked["permissions"].as_object().is_none_or(|m| {
        m.iter().all(|(name, want)| {
            set.granted
                .iter()
                .any(|(n, have)| n == name && rank(have) >= want.as_str().and_then(rank))
        })
    });
    let reachable = asked["repositories"].as_array().is_none_or(|repos| {
        repos
            .iter()
            .all(|r| set.repositories.iter().any(|have| r == have))
    });
    if !permitted || !reachable {
        return error("422 Unprocessable Entity");
    }
    if let Some(body) = &set.mint_body {
        return ("201 Created", body.clone().into_bytes());
    }
    let expires = chrono::Utc::now() + chrono::Duration::seconds(set.lifetime);
    let token = format!("ghs_faketoken{:04}", state.tokens.len());
    let body = serde_json::json!({
        "token": token,
        "expires_at": expires.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "permissions": asked["permissions"],
    });
    state.tokens.push(token);
    ok("201 Created", body)
}

/// Whether `authorization` is a JWT GitHub would take from the app.
fn is_the_app(authorization: &str, public: &[u8]) -> bool {
    let check = || -> Option<bool> {
        let jwt = authorization.strip_prefix("Bearer ")?;
        let (signed, signature) = jwt.rsplit_once('.')?;
        let (header, claims) = signed.split_once('.')?;
        let part = |p: &str| URL_SAFE_NO_PAD.decode(p).ok();
        let json = |p: &str| serde_json::from_slice::<serde_json::Value>(&part(p)?).ok();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public)
            .verify(signed.as_bytes(), &part(signature)?)
            .ok()?;
        let claims = json(claims)?;
        let now = chrono::Utc::now().timestamp();
        let (iat, exp) = (claims["iat"].as_i64()?, claims["exp"].as_i64()?);
        Some(
            json(header)?["alg"] == "RS256"
                && claims["iss"] == APP_ID
                && iat < now
                && exp > now
                && exp <= now + 600,
        )
    };
    check().unwrap_or(false)
}
