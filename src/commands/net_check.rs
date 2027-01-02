//! Connect to a server as a target would, and say whose certificate it presents.
//!
//! [`check`] takes the environment it connects with, and reads nothing of the
//! process's own. heph calls it for itself, and starts itself again as
//! [`SUBCOMMAND`] where a target's command would run ([`main`]).
//!
//! It trusts the CAs in the file that `SSL_CERT_FILE` names, and no others: a tool
//! that reads that file reads nothing else. Without a file, only a public CA counts,
//! because a tool can have a list of its own. The report then also says whether the
//! system trusts the certificate. The check sends no request.
//!
//! [`check_from_heph`] is for a target whose driver connects from heph's process. It
//! trusts what the HTTP clients of heph trust.

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hexecrunner::machine::OwnEnv;
use hexecrunner::machine::certs::{CertSet, sha256};
use hexecrunner::machine::store::{OsCas, OsStore, SystemStore};
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::ring;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use trust::{List, Recorder, Trust};

mod trust;

/// The hidden subcommand that heph starts itself with: `heph __net-check <host>`.
pub const SUBCOMMAND: &str = "__net-check";

/// How long a check may take, the look-up of the address included.
pub const LIMIT: Duration = Duration::from_secs(10);

/// What the line of [`main`] with the report starts with: what a runner starts
/// the check with may print lines of its own.
const REPORT_PREFIX: &str = "heph-net-check ";

/// More than any proxy's answer to `CONNECT`.
const MAX_PROXY_ANSWER: usize = 64 * 1024;

/// The CAs that count if the environment names no CA file.
pub struct Lists {
    /// The CAs that programs with a list of their own have too.
    pub public: CertSet,
    pub system: Arc<dyn OsStore>,
    /// The verifier of heph's own clients, for a check of heph itself. It alone then
    /// decides, and the lists only explain its answer.
    pub own: Option<Arc<dyn ServerCertVerifier>>,
}

impl Lists {
    /// The public CAs are those of Mozilla on every system. The system's own list
    /// cannot say it: on Linux, an admin can write a CA straight into that list.
    pub fn new(system: Arc<dyn OsStore>) -> Self {
        let public = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned();
        Self {
            public: public.collect(),
            system,
            own: None,
        }
    }
}

/// The CAs of the system and those that heph's own clients add to them.
struct WithRoots(Arc<dyn OsStore>);

impl OsStore for WithRoots {
    fn read(&self) -> anyhow::Result<OsCas> {
        let cas = self.0.read()?;
        let roots = ca_roots::client::roots().iter().cloned().collect();
        Ok(OsCas {
            added: cas.added.union(&roots),
            ..cas
        })
    }
}

/// What came of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum CheckResult {
    /// The target accepts the certificate. It verifies against the CA file, or
    /// without one, against the public CAs. From heph itself, it verifies with the
    /// CAs of heph's own clients.
    Verified,
    /// The certificate does not verify against the CA file. From heph itself, it does
    /// not verify with the CAs of heph's own clients.
    Untrusted,
    /// No TLS server answered.
    Unreachable,
    /// The proxy did not open the connection.
    ProxyRefused,
    /// The environment names no CA file, and the certificate does not verify against
    /// the public CAs.
    NoBundle,
    /// heph could not connect in the way that the target does, could not read a list
    /// of CAs that decides the result, or cannot verify the kind of key or signature
    /// of a CA that decides it.
    NotRun,
}

/// What [`check`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Without a `:443`.
    pub host: String,
    pub result: CheckResult,
    /// Why it is not [`CheckResult::Verified`].
    pub detail: Option<String>,
    /// The value of `SSL_CERT_FILE`.
    pub ca_file: Option<String>,
    /// The proxy that it went through, without a user name or password.
    pub proxy: Option<String>,
    /// The certificates that the server presented, its own first.
    #[serde(with = "der")]
    pub presented: Vec<CertificateDer<'static>>,
    /// The CA that signed them, if it is in the CA file, or without one, if it is
    /// public or in the system's list. `None` if heph cannot verify that it signed.
    #[serde(with = "der")]
    pub signed_by: Option<CertificateDer<'static>>,
    /// `signed_by` is a public CA.
    pub signer_is_public: bool,
    /// The CA file has `signed_by`, but not the root CA above it.
    pub lacks_root: bool,
    /// heph could read the CA file, or without one the system's CAs, and none of
    /// them signed the certificates. This system does not refuse the CA that did.
    pub unknown_ca: bool,
    /// Without a CA file: whether the certificate verifies against the system's
    /// CAs. `None` with a CA file, without a certificate, from heph itself, or if heph
    /// cannot tell.
    pub system_trusts: Option<bool>,
}

/// A target cannot use the server, or the check could not find out. The report is
/// printed, so `main.rs` exits 1 and prints nothing more.
#[derive(Debug)]
pub struct CheckFailed;

impl std::fmt::Display for CheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the check of the server did not succeed")
    }
}

impl std::error::Error for CheckFailed {}

impl Report {
    /// Of a check that has not connected yet.
    fn new(server: &Server) -> Self {
        Self {
            host: server.to_string(),
            result: CheckResult::Unreachable,
            detail: None,
            ca_file: None,
            proxy: None,
            presented: Vec::new(),
            signed_by: None,
            signer_is_public: false,
            lacks_root: false,
            unknown_ca: false,
            system_trusts: None,
        }
    }

    /// Of a check that heph could not start where the target runs, or that would say
    /// nothing about the target.
    pub fn not_run(host: &str, why: String) -> anyhow::Result<Self> {
        Ok(Self {
            result: CheckResult::NotRun,
            detail: Some(why),
            ..Self::new(&Server::parse(host)?)
        })
    }
}

/// Certificates as base64.
mod der {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error as _};

    pub(super) fn serialize<S: Serializer>(certs: &impl Certs, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(certs.all().iter().map(|c| STANDARD.encode(c)))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>, C: Certs>(d: D) -> Result<C, D::Error> {
        let certs = Vec::<String>::deserialize(d)?;
        let certs: Result<Vec<_>, _> = certs.iter().map(|c| STANDARD.decode(c)).collect();
        let certs = certs.map_err(D::Error::custom)?;
        Ok(C::of(certs.into_iter().map(CertificateDer::from)))
    }

    pub(super) trait Certs {
        fn all(&self) -> &[CertificateDer<'static>];
        fn of(certs: impl Iterator<Item = CertificateDer<'static>>) -> Self;
    }

    impl Certs for Vec<CertificateDer<'static>> {
        fn all(&self) -> &[CertificateDer<'static>] {
            self
        }
        fn of(certs: impl Iterator<Item = CertificateDer<'static>>) -> Self {
            certs.collect()
        }
    }

    impl Certs for Option<CertificateDer<'static>> {
        fn all(&self) -> &[CertificateDer<'static>] {
            self.as_slice()
        }
        fn of(mut certs: impl Iterator<Item = CertificateDer<'static>>) -> Self {
            certs.next()
        }
    }
}

/// The subject of a certificate, and its issuer. `None` if it cannot be parsed.
pub fn names(cert: &CertificateDer<'_>) -> Option<(String, String)> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert).ok()?;
    Some((name(cert.subject()), name(cert.issuer())))
}

/// Whether `cert` is the certificate of a CA. False if it cannot be parsed.
pub fn is_ca(cert: &CertificateDer<'_>) -> bool {
    x509_parser::parse_x509_certificate(cert).is_ok_and(|(_, cert)| cert.is_ca())
}

/// The common name, or the whole name without one, on one line.
fn name(of: &x509_parser::x509::X509Name<'_>) -> String {
    let common = of.iter_common_name().next().and_then(|n| n.as_str().ok());
    printable(&common.map_or_else(|| of.to_string(), str::to_string))
}

/// `text`, which a peer chose, on one line and not endless.
fn printable(text: &str) -> String {
    let text = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    text.take(200).collect::<String>().trim().to_string()
}

/// `host` as it is, if [`check`] can take it.
pub fn parse_host(host: &str) -> anyhow::Result<String> {
    Server::parse(host).map(|_| host.to_string())
}

/// Connect to `host`, a name or an address, with a port or not, in the
/// environment `env`. Blocks, for at most [`LIMIT`].
///
/// An error is a `host` that is none: a server that does not answer is a
/// [`Report`].
pub fn check(host: &str, env: OwnEnv, lists: Lists) -> anyhow::Result<Report> {
    check_within(host, env, lists, LIMIT)
}

/// Like [`check`], but as heph's own clients connect. `env` is the environment of
/// this process, and `system` the CAs of this machine.
///
/// The verifier is the one that reqwest makes for these clients, with the same roots.
pub fn check_from_heph(
    host: &str,
    env: OwnEnv,
    system: Arc<dyn OsStore>,
) -> anyhow::Result<Report> {
    use rustls_platform_verifier::Verifier;
    let provider = Arc::new(ring::default_provider());
    let roots = ca_roots::client::roots().iter().cloned();
    let own = match Verifier::new_with_extra_roots(roots, provider) {
        Ok(own) => Arc::new(own),
        Err(e) => {
            let why = format!("heph's own clients cannot load the CAs that they trust: {e}");
            return Report::not_run(host, why);
        }
    };
    let lists = Lists {
        own: Some(own),
        ..Lists::new(Arc::new(WithRoots(system)))
    };
    check(host, env, lists)
}

fn check_within(host: &str, env: OwnEnv, lists: Lists, limit: Duration) -> anyhow::Result<Report> {
    let server = Server::parse(host)?;
    let progress = Arc::new(Mutex::new(Progress {
        report: Report {
            ca_file: var(&env, "SSL_CERT_FILE").map(|v| v.to_string_lossy().into_owned()),
            ..Report::new(&server)
        },
        doing: "start",
        ended: false,
    }));
    let ends = Instant::now() + limit;
    let (done, ended) = std::sync::mpsc::channel();
    // A thread, since nothing else ends a look-up of an address, or a server
    // that sends a byte now and then.
    std::thread::Builder::new()
        .name("heph-net-check".to_string())
        .spawn({
            let progress = Arc::clone(&progress);
            move || {
                let connection = Connection {
                    server,
                    env,
                    lists,
                    ends,
                    progress,
                };
                connection.run();
                // Nobody waits any more after the limit.
                _ = done.send(());
            }
        })
        .context("start a thread to connect")?;
    let waited = ended.recv_timeout(limit);
    lock(&progress)
        .report(waited, limit)
        .with_context(|| format!("connect to {host}: the check panicked"))
}

fn lock(progress: &Mutex<Progress>) -> std::sync::MutexGuard<'_, Progress> {
    progress.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Progress {
    report: Report,
    /// What it waits for.
    doing: &'static str,
    /// The report has the result.
    ended: bool,
}

impl Progress {
    /// The report after `waited`, or `None` if the check panicked. The check can end
    /// after the wait does and before this: the result then counts, not the wait.
    fn report(&self, waited: Result<(), RecvTimeoutError>, limit: Duration) -> Option<Report> {
        let mut report = self.report.clone();
        if !self.ended {
            if waited == Err(RecvTimeoutError::Disconnected) {
                return None;
            }
            let limit = hcore::units::format_duration(limit);
            report.detail = Some(format!("{}: no answer within {limit}", self.doing));
        }
        Some(report)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    /// Without the brackets of an IPv6 address.
    name: String,
    port: u16,
}

impl Server {
    fn parse(host: &str) -> anyhow::Result<Self> {
        let not_a_host = || {
            format!(
                "{host:?} is not a host: give a name or an address, and a port if it is not \
                 443, like `example.com` or `example.com:8443`"
            )
        };
        anyhow::ensure!(
            !host.contains(['/', '@', '?', '#', '\\']) && !host.trim().is_empty(),
            not_a_host()
        );
        let url = url::Url::parse(&format!("https://{host}")).with_context(not_a_host)?;
        let name = url.host_str().with_context(not_a_host)?;
        Ok(Self {
            name: name.trim_matches(['[', ']']).to_string(),
            port: url.port().unwrap_or(443),
        })
    }

    /// `name:port`, as `CONNECT` wants it.
    fn authority(&self) -> String {
        if self.name.contains(':') {
            format!("[{}]:{}", self.name, self.port)
        } else {
            format!("{}:{}", self.name, self.port)
        }
    }
}

impl std::fmt::Display for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let whole = self.authority();
        f.write_str(whole.strip_suffix(":443").unwrap_or(&whole))
    }
}

fn var<'a>(env: &'a OwnEnv, name: &str) -> Option<&'a OsString> {
    env.get(OsStr::new(name)).filter(|v| !v.is_empty())
}

/// A proxy variable's value, whichever the case of its name.
fn proxy_var(env: &OwnEnv, name: &str) -> Option<String> {
    let value = var(env, &name.to_ascii_lowercase()).or_else(|| var(env, name))?;
    Some(value.to_string_lossy().trim().to_string())
}

/// The proxy that `env` has for `server`.
fn proxy_for(env: &OwnEnv, server: &Server) -> anyhow::Result<Option<Proxy>> {
    let proxy = proxy_var(env, "HTTPS_PROXY").or_else(|| proxy_var(env, "ALL_PROXY"));
    let Some(proxy) = proxy.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let skipped = proxy_var(env, "NO_PROXY").unwrap_or_default();
    if skipped.split(',').any(|entry| is_for(entry.trim(), server)) {
        return Ok(None);
    }
    Proxy::parse(&proxy).map(Some)
}

/// Whether the entry of `NO_PROXY` names `server`: a domain, with those below
/// it, an address, or `*`.
fn is_for(entry: &str, server: &Server) -> bool {
    if entry == "*" {
        return true;
    }
    let (entry, port) = match entry.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') || name.ends_with(']') => (name, Some(port)),
        _ => (entry, None),
    };
    if port.is_some_and(|p| p != server.port.to_string()) {
        return false;
    }
    let entry = entry.trim_matches(['[', ']']).to_ascii_lowercase();
    let entry = entry.trim_start_matches('*').trim_start_matches('.');
    !entry.is_empty()
        && server
            .name
            .strip_suffix(entry)
            .is_some_and(|below| below.is_empty() || below.ends_with('.'))
}

/// The proxy schemes that tools know. A value with any other scheme can be a
/// password in the wrong place.
const PROXY_SCHEMES: [&str; 6] = ["http", "https", "socks4", "socks4a", "socks5", "socks5h"];

/// The URL in the proxy variable's value `proxy`, or `None` if any part of a
/// password could be in its scheme, host or port.
///
/// A password with a `/`, `?` or `#` that is not escaped ends the host early, so
/// that the user name parses as the host. The `@` then comes after the host.
pub fn proxy_url(proxy: &str) -> Option<url::Url> {
    // Tools take a value without a scheme as `http`.
    let url = if proxy.contains("://") {
        url::Url::parse(proxy)
    } else {
        url::Url::parse(&format!("http://{proxy}"))
    };
    let url = url.ok()?;
    let host = url.host_str().filter(|h| !h.is_empty())?;
    let after_host = [Some(url.path()), url.query(), url.fragment()];
    // `%` in a host can be an escaped `@` or `:`.
    let hides_a_password = !PROXY_SCHEMES.contains(&url.scheme())
        || host.contains('%')
        || after_host.into_iter().flatten().any(|p| p.contains('@'));
    (!hides_a_password).then_some(url)
}

struct Proxy {
    server: Server,
    /// Of `Proxy-Authorization`. A secret.
    auth: Option<String>,
}

impl Proxy {
    /// No error has the URL in it, which can hold a password.
    fn parse(proxy: &str) -> anyhow::Result<Self> {
        let url = proxy_url(proxy).context("heph cannot read the value of the proxy variable")?;
        anyhow::ensure!(
            url.scheme() == "http",
            "this check cannot go through a proxy of the kind `{}`, only `http`",
            url.scheme()
        );
        let name = url.host_str().context("the proxy variable names no host")?;
        let decoded = |part: &str| percent_encoding::percent_decode_str(part).collect::<Vec<u8>>();
        let auth = (!url.username().is_empty() || url.password().is_some()).then(|| {
            let mut pair = decoded(url.username());
            pair.push(b':');
            pair.extend(decoded(url.password().unwrap_or_default()));
            format!("Basic {}", STANDARD.encode(pair))
        });
        Ok(Self {
            server: Server {
                name: name.trim_matches(['[', ']']).to_string(),
                port: url.port().unwrap_or(80),
            },
            auth,
        })
    }
}

/// Why the check cannot say what the target accepts, if the CA file of `env` does not
/// exist.
fn no_ca_file(env: &OwnEnv) -> Option<String> {
    let file = Path::new(var(env, "SSL_CERT_FILE")?);
    matches!(file.try_exists(), Ok(false)).then(|| {
        format!(
            "SSL_CERT_FILE names {}. This file does not exist where the check ran, and the \
             check does not build what the target depends on",
            file.display()
        )
    })
}

/// Why the check did not succeed.
struct Failed(CheckResult, String);

struct Connection {
    server: Server,
    env: OwnEnv,
    lists: Lists,
    /// When nobody waits any more.
    ends: Instant,
    progress: Arc<Mutex<Progress>>,
}

impl Connection {
    fn doing(&self, what: &'static str) {
        lock(&self.progress).doing = what;
    }

    fn run(&self) {
        let connected = self.connect();
        let mut progress = lock(&self.progress);
        progress.ended = true;
        match connected {
            Ok(()) => progress.report.result = CheckResult::Verified,
            Err(Failed(result, detail)) => {
                progress.report.result = result;
                progress.report.detail = Some(detail);
            }
        }
    }

    fn connect(&self) -> Result<(), Failed> {
        let unreachable = |e: anyhow::Error| Failed(CheckResult::Unreachable, format!("{e:#}"));
        // For heph itself, its own clients decide what a missing file means.
        if self.lists.own.is_none()
            && let Some(why) = no_ca_file(&self.env)
        {
            return Err(Failed(CheckResult::NotRun, why));
        }
        let proxy = proxy_for(&self.env, &self.server).map_err(|e| {
            // Another tool can perhaps use this proxy.
            Failed(CheckResult::NotRun, format!("{e:#}"))
        })?;
        let mut socket = match &proxy {
            Some(proxy) => {
                let shown = format!("http://{}", proxy.server.authority());
                lock(&self.progress).report.proxy = Some(shown);
                self.doing("connect to the proxy");
                let mut socket = self.dial(&proxy.server).map_err(unreachable)?;
                self.doing("ask the proxy for the connection");
                self.tunnel(&mut socket, proxy)?;
                socket
            }
            None => {
                self.doing("connect");
                self.dial(&self.server).map_err(unreachable)?
            }
        };
        self.doing("the TLS handshake");
        self.handshake(&mut socket)
    }

    /// A connection to the first address of `server` that takes one.
    fn dial(&self, server: &Server) -> anyhow::Result<TcpStream> {
        let at = server.authority();
        let addrs: Vec<_> = (server.name.as_str(), server.port)
            .to_socket_addrs()
            .with_context(|| format!("look up {}", server.name))?
            .collect();
        let socket = first_to_answer(&addrs, self.ends, TcpStream::connect_timeout)
            .with_context(|| format!("{} has no address", server.name))?
            .with_context(|| format!("connect to {at}"))?;
        // Ends this thread after nobody waits for it, and not before.
        let limit = self.ends.saturating_duration_since(Instant::now()) + LIMIT;
        socket
            .set_read_timeout(Some(limit))
            .and_then(|()| socket.set_write_timeout(Some(limit)))
            .with_context(|| format!("limit the time of the connection to {at}"))?;
        Ok(socket)
    }

    fn tunnel(&self, socket: &mut TcpStream, proxy: &Proxy) -> Result<(), Failed> {
        let at = self.server.authority();
        let auth = proxy.auth.as_ref();
        let auth = auth.map_or_else(String::new, |a| format!("Proxy-Authorization: {a}\r\n"));
        let ask = format!("CONNECT {at} HTTP/1.1\r\nHost: {at}\r\n{auth}\r\n");
        let refused = |why: String| Failed(CheckResult::ProxyRefused, why);
        socket
            .write_all(ask.as_bytes())
            .map_err(|e| refused(format!("ask the proxy: {e}")))?;
        // A byte at a time: what follows the answer is the server's.
        let (mut answer, mut byte) = (Vec::new(), [0u8]);
        while !answer.ends_with(b"\r\n\r\n") {
            match socket.read(&mut byte) {
                Ok(0) => return Err(refused("the proxy closed the connection".to_string())),
                Ok(_) if answer.len() < MAX_PROXY_ANSWER => answer.extend(byte),
                Ok(_) => return Err(refused("the proxy's answer has no end".to_string())),
                Err(e) => return Err(refused(format!("read the proxy's answer: {e}"))),
            }
        }
        let answer = String::from_utf8_lossy(&answer);
        let status = answer.lines().next().unwrap_or_default();
        let code = status.split(' ').nth(1).unwrap_or_default();
        if status.starts_with("HTTP/") && code.len() == 3 && code.starts_with('2') {
            return Ok(());
        }
        Err(refused(format!(
            "the proxy answered `{}`",
            printable(status)
        )))
    }

    fn handshake(&self, socket: &mut TcpStream) -> Result<(), Failed> {
        let unreachable =
            |e: String| Failed(CheckResult::Unreachable, format!("TLS handshake: {e}"));
        // A tool finds a relative path from its folder, but `read_source` refuses one.
        let ca_file = var(&self.env, "SSL_CERT_FILE")
            // For heph itself, the file only adds to the system's list ([`WithRoots`]).
            .filter(|_| self.lists.own.is_none())
            .map(|file| std::path::absolute(file).unwrap_or_else(|_| PathBuf::from(file)));
        let provider = Arc::new(ring::default_provider());
        let verifier = Arc::new(Recorder {
            trusts: Trust::all(ca_file.as_deref(), &self.lists, &provider),
            own: self.lists.own.clone(),
            provider: Arc::clone(&provider),
            seen: Mutex::new(None),
        });
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| unreachable(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::clone(&verifier) as _)
            .with_no_client_auth();
        let name = ServerName::try_from(self.server.name.clone())
            .map_err(|e| unreachable(e.to_string()))?;
        let mut tls = ClientConnection::new(Arc::new(config), name)
            .map_err(|e| unreachable(e.to_string()))?;
        let mut shaken = Ok(());
        while shaken.is_ok() && tls.is_handshaking() {
            shaken = tls.complete_io(socket).map(drop);
        }
        if shaken.is_ok() {
            tls.send_close_notify();
            // The answer is known, whether the server hears of the end or not.
            _ = tls.complete_io(socket);
        }

        let seen = verifier.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(seen) = seen.as_ref() else {
            let why = shaken.err().map_or_else(
                || "the server presented no certificate".to_string(),
                |e| e.to_string(),
            );
            return Err(unreachable(why));
        };
        let verdict = &seen.verdict;
        {
            let mut progress = lock(&self.progress);
            progress.report.presented = seen.chain.clone();
            progress.report.signed_by = verdict.signed_by.clone();
            let public = &self.lists.public;
            let signer = verdict.signed_by.as_ref().map(|ca| sha256(ca));
            progress.report.signer_is_public = signer.is_some_and(|sha| public.contains(&sha));
            progress.report.lacks_root = verdict.lacks_root;
            progress.report.unknown_ca = verdict.unknown_ca;
            progress.report.system_trusts = seen.system_trusts;
        }
        let no_file = "SSL_CERT_FILE is not set";
        let failed = match (&verdict.accepts, verdict.list) {
            (accepts, _) if self.lists.own.is_some() => {
                let why = accepts.as_ref().err();
                why.map(|(_, why)| (CheckResult::Untrusted, why.clone()))
            }
            (Ok(()), List::File | List::Public) => None,
            (Ok(()), List::System) => Some((CheckResult::NoBundle, no_file.to_string())),
            (Err((_, why)), _) if verdict.unverifiable => Some((CheckResult::NotRun, why.clone())),
            (Err((_, why)), List::File) => Some((CheckResult::Untrusted, why.clone())),
            (Err((_, why)), _) if verdict.unreadable => Some((
                CheckResult::NotRun,
                format!(
                    "no public CA signed the certificate, and heph cannot read the system's list \
                     of CAs:\n{why}"
                ),
            )),
            (Err((_, why)), _) => Some((CheckResult::NoBundle, format!("{no_file}\n{why}"))),
        };
        if let Some((result, why)) = failed {
            return Err(Failed(result, why));
        }
        shaken.map_err(|e| unreachable(e.to_string()))
    }
}

/// What `connect` gives for the first of `addrs` that takes a connection, or for
/// the last. Each address gets an equal part of the time until `ends`, so that one
/// that never answers leaves time for the others.
fn first_to_answer<T>(
    addrs: &[SocketAddr],
    ends: Instant,
    connect: impl Fn(&SocketAddr, Duration) -> std::io::Result<T>,
) -> Option<std::io::Result<T>> {
    let mut last = None;
    for (i, addr) in addrs.iter().enumerate() {
        let time = ends.saturating_duration_since(Instant::now());
        let limit = match u32::try_from(addrs.len() - i) {
            // Longer than the check: with the same length, the socket can end
            // first, and the report then has the error of the socket.
            Ok(..=1) => time + LIMIT,
            // A length of zero is an error.
            left => (time / left.unwrap_or(u32::MAX)).max(Duration::from_millis(1)),
        };
        let got = connect(addr, limit);
        if got.is_ok() {
            return Some(got);
        }
        last = Some(got);
    }
    last
}

/// The host of `heph __net-check <host>`, if `args` is that command.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Option<OsString> {
    let mut args = args.into_iter().skip(1);
    let first = args.next()?;
    (first == SUBCOMMAND).then(|| args.next().unwrap_or_default())
}

/// The hidden command: [`check`] in the environment of this process, and the
/// report on stdout. It exits 0 whatever the report says.
pub fn main(host: &OsStr) -> ! {
    let env: OwnEnv = std::env::vars_os().collect();
    let lists = Lists::new(Arc::new(SystemStore));
    let report = check(&host.to_string_lossy(), env, lists);
    let written = report.and_then(|report| {
        let line = line(&report)?;
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .context("print the report")
    });
    if let Err(e) = written {
        // The one that started it reads this.
        _ = writeln!(std::io::stderr(), "heph {SUBCOMMAND}: {e:#}");
        std::process::exit(1);
    }
    std::process::exit(0)
}

/// What [`main`] prints for [`read_report`].
pub(crate) fn line(report: &Report) -> anyhow::Result<String> {
    let json = serde_json::to_string(report).context("write the report")?;
    Ok(format!("{REPORT_PREFIX}{json}"))
}

/// The report in what [`main`] printed, whatever is around it.
pub fn read_report(stdout: &str) -> anyhow::Result<Report> {
    let lines = stdout.lines();
    let json = lines
        .filter_map(|l| l.split_once(REPORT_PREFIX))
        .map(|(_, json)| json)
        .next_back()
        .context("the check printed no report")?;
    serde_json::from_str(json.trim_end()).context("parse the check's report")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexecrunner::machine::store::OsCas;
    use rustls::pki_types::pem::PemObject as _;
    use std::net::TcpListener;
    use tls_testkit::{Certs, Interceptor};

    /// A system with these CAs. heph cannot read the list of a system without any.
    struct Store(Option<OsCas>);

    impl OsStore for Store {
        fn read(&self) -> anyhow::Result<OsCas> {
            self.0.clone().context("the store is broken")
        }
    }

    /// The list of a system that ships one public CA, which signs nothing here.
    fn shipped() -> OsCas {
        let public = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().take(1);
        OsCas {
            public: public.cloned().collect(),
            ..OsCas::default()
        }
    }

    /// The same, with `ca`, which an admin added.
    fn added(ca: CertificateDer<'static>) -> OsCas {
        OsCas {
            added: [ca].into_iter().collect(),
            ..shipped()
        }
    }

    fn ca(of: &Interceptor) -> CertificateDer<'static> {
        CertificateDer::from_pem_slice(of.ca_pem().as_bytes()).expect("a CA")
    }

    fn ca_name(of: &Interceptor) -> String {
        format!("heph test interceptor {}", of.addr().port())
    }

    struct Case {
        dir: tempfile::TempDir,
        env: OwnEnv,
        /// The public CAs.
        public: CertSet,
        system: Option<OsCas>,
    }

    impl Case {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("tempdir"),
                env: OwnEnv::new(),
                public: CertSet::default(),
                system: Some(shipped()),
            }
        }

        fn var(mut self, name: &str, value: impl Into<OsString>) -> Self {
            self.env.insert(name.into(), value.into());
            self
        }

        /// With a CA file of the CAs of `of`.
        fn trusting(self, of: &[&Interceptor]) -> Self {
            let text: String = of.iter().map(|i| i.ca_pem()).collect();
            self.with_file(&text)
        }

        /// With a CA file that has this text.
        fn with_file(self, text: &str) -> Self {
            let file = self.dir.path().join("ca.pem");
            std::fs::write(&file, text).expect("write");
            self.var("SSL_CERT_FILE", file)
        }

        fn check(self, host: &str) -> Report {
            let lists = Lists {
                public: self.public,
                system: Arc::new(Store(self.system)),
                own: None,
            };
            check_within(host, self.env, lists, Duration::from_secs(5)).expect("a host")
        }
    }

    /// Answers each connection with `answer`, after the peer's first bytes, and
    /// gives what the peer sent.
    fn answering(answer: Option<&'static str>) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
        let addr = listener.local_addr().expect("its port").to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for socket in listener.incoming() {
                let mut socket = socket.expect("a connection");
                let mut asked = [0; 4096];
                let n = socket.read(&mut asked).expect("read");
                let asked = asked.get(..n).expect("what was read");
                if tx.send(String::from_utf8_lossy(asked).into()).is_err() {
                    return;
                }
                match answer {
                    Some(answer) => socket.write_all(answer.as_bytes()).expect("answer"),
                    // Open, and silent.
                    None => held.push(socket),
                }
            }
        });
        (addr, rx)
    }

    #[test]
    fn a_ca_in_the_file_verifies_and_is_named() {
        let (corp, other) = (Interceptor::start(), Interceptor::start());
        let (corp, other) = (corp.expect("start"), other.expect("start"));
        let report = Case::new()
            .trusting(&[&other, &corp])
            .check(&corp.addr().to_string());
        assert_eq!(
            (report.result, report.detail),
            (CheckResult::Verified, None),
            "{:?}",
            report.presented
        );
        assert_eq!(report.signed_by, Some(ca(&corp)));
        let leaf = report.presented.first().and_then(names).expect("a name");
        assert_eq!(leaf.1, ca_name(&corp));
        assert_eq!(corp.wait_trusted(1), 1);
    }

    /// The system's CAs do not count where there is a file: a tool that reads the
    /// file does not read them.
    #[test]
    fn a_ca_that_only_the_system_trusts_does_not_verify() {
        let (corp, other) = (Interceptor::start(), Interceptor::start());
        let (corp, other) = (corp.expect("start"), other.expect("start"));
        let mut case = Case::new().trusting(&[&other]);
        case.system = Some(added(ca(&corp)));
        let report = case.check(&corp.addr().to_string());
        assert_eq!(report.result, CheckResult::Untrusted);
        assert_eq!(
            report.detail.as_deref(),
            Some("no CA in the CA file signed it")
        );
        assert_eq!((report.signed_by, report.system_trusts), (None, None));
        // Kept all the same, which is how its CA has a name.
        let leaf = report.presented.first().and_then(names).expect("a name");
        assert_eq!(leaf.1, ca_name(&corp));
        assert_eq!(corp.trusted(), 0);
    }

    /// Without this, a check passes with a CA that OpenSSL and Go refuse: rustls does
    /// not look at the dates of a CA.
    #[test]
    fn an_expired_ca_does_not_verify_and_is_the_reason() {
        let old = Interceptor::start_with(Certs {
            ca_expired: true,
            ..Certs::default()
        });
        let old = old.expect("start");
        let why = format!(
            "the CA {:?} that signed it expired on 2001-01-01",
            ca_name(&old)
        );
        let host = old.addr().to_string();
        let report = Case::new().trusting(&[&old]).check(&host);
        assert_eq!(report.result, CheckResult::Untrusted);
        assert_eq!(report.detail.as_ref(), Some(&why));
        assert_eq!(report.signed_by, Some(ca(&old)));

        let mut case = Case::new();
        case.system = Some(added(ca(&old)));
        let report = case.check(&host);
        assert_eq!(report.system_trusts, Some(false));
        let detail = report.detail.expect("why");
        assert!(detail.ends_with(&why), "{detail}");
        assert_eq!(old.trusted(), 0);
    }

    /// Without this, the report names a CA that a company replaced as the one that
    /// signed the certificate.
    #[test]
    fn a_ca_with_the_name_of_the_signer_and_another_key_is_not_the_signer() {
        let start = |server_expired| {
            let ca_name = Some("Corp Root".to_string());
            let certs = Certs {
                ca_name,
                server_expired,
                ..Certs::default()
            };
            Interceptor::start_with(certs).expect("start")
        };
        for expired in [false, true] {
            let (first, second) = (start(expired), start(expired));
            for (server, other) in [(&first, &second), (&second, &first)] {
                let host = server.addr().to_string();
                let report = Case::new().trusting(&[other]).check(&host);
                assert_eq!(report.result, CheckResult::Untrusted);
                assert_eq!((report.signed_by, report.unknown_ca), (None, true));

                let report = Case::new().trusting(&[&first, &second]).check(&host);
                assert_eq!(report.signed_by, Some(ca(server)));
                assert!(!report.unknown_ca);
                let accepted = report.result == CheckResult::Verified;
                assert_eq!(accepted, !expired, "{:?}", report.detail);
                if expired {
                    let detail = report.detail.expect("why");
                    assert!(detail.starts_with("the certificate "), "{detail}");
                    assert!(detail.ends_with(" expired on 2001-01-01"), "{detail}");
                }
            }
        }
    }

    /// The build of the target can make the file. Without this, the check says that
    /// the target does not accept a server that it accepts.
    #[test]
    fn a_ca_file_that_does_not_exist_is_named_and_not_judged() {
        let corp = Interceptor::start().expect("start");
        let host = corp.addr().to_string();
        for file in ["no-ca.pem", "../no-certs/ca.pem", "/not/there.pem"] {
            // A public CA changes nothing: a tool with the variable does not use it.
            let mut case = Case::new().var("SSL_CERT_FILE", file);
            case.public = [ca(&corp)].into_iter().collect();
            let report = case.check(&host);
            assert_eq!(report.result, CheckResult::NotRun, "{file}");
            let why = format!(
                "SSL_CERT_FILE names {file}. This file does not exist where the check ran, and \
                 the check does not build what the target depends on"
            );
            assert_eq!(report.detail, Some(why));
            assert_eq!(report.presented, [], "{file}");
        }
    }

    #[test]
    fn a_relative_path_of_a_ca_file_that_exists_is_used() {
        let corp = Interceptor::start().expect("start");
        let mut case = Case::new().trusting(&[&corp]);
        let file = case.dir.path().join("ca.pem");
        // More `..` than folders still ends at the root.
        let up = "../".repeat(std::env::current_dir().expect("cwd").components().count());
        let below_root = file.strip_prefix("/").expect("an absolute path");
        case = case.var("SSL_CERT_FILE", Path::new(&up).join(below_root));
        let report = case.check(&corp.addr().to_string());
        assert_eq!(report.result, CheckResult::Verified, "{:?}", report.detail);
    }

    #[test]
    fn an_address_that_never_answers_leaves_time_for_the_next() {
        let addr = |n| SocketAddr::from(([192, 0, 2, n], 443));
        let addrs = [addr(1), addr(2), addr(3)];
        let ends = Instant::now() + Duration::from_millis(600);
        let limits = Mutex::new(Vec::new());
        let got = first_to_answer(&addrs, ends, |at, limit| {
            limits.lock().expect("lock").push(limit);
            if *at == addr(2) {
                return Ok(*at);
            }
            std::thread::sleep(limit);
            Err(std::io::ErrorKind::TimedOut.into())
        });
        assert_eq!(got.expect("an address").expect("an answer"), addr(2));
        let limits = limits.into_inner().expect("lock");
        assert_eq!(limits.len(), 2);
        assert!(limits[0] <= Duration::from_millis(200), "{limits:?}");

        // The last one gets more than the rest: the check ends first.
        let ends = Instant::now();
        let got = first_to_answer(&addrs[..1], ends, |_, limit| Ok(limit));
        let limit = got.expect("an address").expect("an answer");
        assert!(limit >= LIMIT, "{limit:?}");
        assert!(first_to_answer(&[], ends, |_, _| Ok(())).is_none());
    }

    /// Without this, a check that ends just after the limit is verified and has the
    /// reason that nothing answered.
    #[test]
    fn a_result_that_comes_with_the_limit_counts() {
        let server = Server::parse("a.corp").expect("a host");
        let mut progress = Progress {
            report: Report {
                result: CheckResult::Verified,
                ..Report::new(&server)
            },
            doing: "connect",
            ended: true,
        };
        let limit = Duration::from_secs(10);
        let late = progress.report(Err(RecvTimeoutError::Timeout), limit);
        let late = late.expect("a report");
        assert_eq!((late.result, late.detail), (CheckResult::Verified, None));

        progress.ended = false;
        progress.report.result = CheckResult::Unreachable;
        let none = progress.report(Err(RecvTimeoutError::Timeout), limit);
        let detail = none.expect("a report").detail;
        assert_eq!(detail.as_deref(), Some("connect: no answer within 10s"));
        let panicked = progress.report(Err(RecvTimeoutError::Disconnected), limit);
        assert_eq!(panicked, None);
    }

    #[test]
    fn a_ca_file_that_heph_cannot_read_trusts_nobody() {
        let corp = Interceptor::start().expect("start");
        let case = Case::new();
        let folder = case.dir.path().to_path_buf();
        let report = case
            .var("SSL_CERT_FILE", &folder)
            .check(&corp.addr().to_string());
        assert_eq!(report.result, CheckResult::Untrusted);
        let detail = report.detail.expect("why");
        let why = format!("read the CA file {}", folder.display());
        assert!(detail.contains(&why), "{detail}");
        assert_eq!(report.presented.len(), 1);
    }

    #[test]
    fn without_a_file_the_system_is_asked_and_it_is_no_success() {
        let corp = Interceptor::start().expect("start");
        for trusts in [true, false] {
            let mut case = Case::new();
            // An empty value names no file.
            case = case.var("SSL_CERT_FILE", "");
            if trusts {
                case.system = Some(added(ca(&corp)));
            }
            let report = case.check(&corp.addr().to_string());
            assert_eq!(report.result, CheckResult::NoBundle);
            assert_eq!(report.system_trusts, Some(trusts));
            assert_eq!(report.signed_by, trusts.then(|| ca(&corp)));
        }
    }

    /// On Linux, an admin can write a CA straight into the list that the system
    /// ships. Without this, the check passes with a CA that a tool with a list of its
    /// own refuses.
    #[test]
    fn a_ca_in_the_shipped_list_of_the_system_is_not_public_for_that() {
        let corp = Interceptor::start().expect("start");
        let mut case = Case::new();
        case.system = Some(OsCas {
            public: [ca(&corp)].into_iter().collect(),
            ..OsCas::default()
        });
        let report = case.check(&corp.addr().to_string());
        assert_eq!(report.result, CheckResult::NoBundle);
        assert_eq!(report.system_trusts, Some(true));
        assert_eq!(report.signed_by, Some(ca(&corp)));
        assert!(!report.signer_is_public);
    }

    /// Without this, a public CA that an admin adds to the system stops being public,
    /// and the check fails.
    #[test]
    fn a_public_ca_that_was_also_added_is_public() {
        let server = Interceptor::start().expect("start");
        let mut case = Case::new();
        case.public = [ca(&server)].into_iter().collect();
        case.system = Some(added(ca(&server)));
        let report = case.check(&server.addr().to_string());
        assert_eq!(
            (report.result, report.detail),
            (CheckResult::Verified, None)
        );
        assert_eq!(report.signed_by, Some(ca(&server)));
        assert!(report.signer_is_public);
        assert_eq!(report.system_trusts, Some(true));
    }

    /// Without this, the reason is the text of an error of the TLS library.
    #[test]
    fn an_old_ca_with_an_rsa_key_and_the_name_of_the_signer_is_not_the_signer() {
        let name = "Corp Root";
        let corp = Interceptor::start_with(Certs {
            ca_name: Some(name.to_string()),
            ..Certs::default()
        });
        let corp = corp.expect("start");
        let host = corp.addr().to_string();
        let old = tls_testkit::rsa_ca_pem(name).expect("make the old CA");

        let report = Case::new().with_file(&old).check(&host);
        assert_eq!(report.result, CheckResult::Untrusted);
        assert_eq!(
            report.detail.as_deref(),
            Some("no CA in the CA file signed it")
        );
        assert_eq!((report.signed_by, report.unknown_ca), (None, true));

        let both = format!("{old}{}", corp.ca_pem());
        let report = Case::new().with_file(&both).check(&host);
        assert_eq!(report.result, CheckResult::Verified, "{:?}", report.detail);
        assert_eq!(report.signed_by, Some(ca(&corp)));
    }

    /// Without this, nobody learns why a program that wants the root refuses a
    /// certificate that the check accepts.
    #[test]
    fn a_ca_file_without_the_root_verifies_and_the_report_says_that_it_lacks_the_root() {
        let corp = Interceptor::start_with(Certs {
            below_root: true,
            ..Certs::default()
        });
        let corp = corp.expect("start");
        let root = corp.root_pem().expect("a root");
        let both = format!("{}{root}", corp.ca_pem());
        for (file, lacks_root) in [(corp.ca_pem(), true), (&*both, false), (root, false)] {
            let report = Case::new().with_file(file).check(&corp.addr().to_string());
            assert_eq!(
                (report.result, report.detail),
                (CheckResult::Verified, None)
            );
            assert_eq!(report.lacks_root, lacks_root, "{file}");
            assert_eq!(report.presented.len(), 2);
        }
    }

    /// Without this, the reason is the text of an error of the TLS library.
    #[test]
    fn a_server_certificate_that_is_a_ca_is_not_verified_and_the_reason_is_plain() {
        let start = || {
            let certs = Certs {
                server_is_ca: true,
                ..Certs::default()
            };
            Interceptor::start_with(certs).expect("start")
        };
        let (server, other) = (start(), start());
        let host = server.addr().to_string();
        let report = Case::new().trusting(&[&server]).check(&host);
        assert_eq!(report.presented, [ca(&server)]);
        assert_eq!(report.result, CheckResult::Untrusted);
        assert_eq!(
            report.detail.as_deref(),
            Some(
                "the server's own certificate is a CA, and heph cannot verify such a \
                 certificate. Some programs accept it"
            )
        );
        assert_eq!(report.signed_by, Some(ca(&server)));
        assert!(!report.unknown_ca);

        let report = Case::new().trusting(&[&other]).check(&host);
        assert_eq!(
            report.detail.as_deref(),
            Some("no CA in the CA file signed it")
        );
        assert!(report.unknown_ca);

        // Other programs can trust it, so heph does not say that the system does not.
        let mut case = Case::new();
        case.system = Some(added(ca(&server)));
        let report = case.check(&host);
        assert_eq!(report.result, CheckResult::NoBundle);
        assert_eq!(report.system_trusts, None);
    }

    /// Without this, the report says that the system does not trust a certificate, but
    /// heph does not know it.
    #[test]
    fn a_system_list_that_cannot_be_read_counts_only_if_no_public_ca_signed() {
        let server = Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let unreadable = |public: CertSet| Case {
            public,
            system: None,
            ..Case::new()
        };
        let report = unreadable(CertSet::default()).check(&host);
        assert_eq!(report.result, CheckResult::NotRun);
        assert_eq!(
            report.detail.as_deref(),
            Some(
                "no public CA signed the certificate, and heph cannot read the system's list of \
                 CAs:\nthe store is broken"
            )
        );
        assert_eq!((report.system_trusts, report.unknown_ca), (None, false));

        let report = unreadable([ca(&server)].into_iter().collect()).check(&host);
        assert_eq!(
            (report.result, report.detail),
            (CheckResult::Verified, None)
        );
        assert!(report.signer_is_public);
        assert_eq!(report.system_trusts, None);
    }

    /// On Linux, a list that heph cannot read is empty. Without this, the report says
    /// that the system does not trust a certificate, but heph does not know it.
    #[test]
    fn a_system_list_without_public_cas_counts_as_one_that_cannot_be_read() {
        let server = Interceptor::start().expect("start");
        let host = server.addr().to_string();
        let empty = |public: CertSet| Case {
            public,
            system: Some(OsCas::default()),
            ..Case::new()
        };
        let report = empty(CertSet::default()).check(&host);
        assert_eq!(report.result, CheckResult::NotRun);
        let detail = report.detail.expect("why");
        assert!(
            detail.ends_with("\nheph found no public CAs in this system's list"),
            "{detail}"
        );
        assert_eq!((report.system_trusts, report.unknown_ca), (None, false));

        let report = empty([ca(&server)].into_iter().collect()).check(&host);
        assert_eq!(
            (report.result, report.detail),
            (CheckResult::Verified, None)
        );
    }

    /// Without this, the report says that a CA in the file is not there, or that its
    /// root is missing.
    #[test]
    fn a_ca_whose_key_heph_cannot_verify_is_not_a_missing_ca() {
        let corp = Interceptor::start_with(Certs {
            p521_root: true,
            ..Certs::default()
        });
        let corp = corp.expect("start");
        let host = corp.addr().to_string();
        let root = corp.root_pem().expect("a root");
        let why = |list| {
            format!(
                "heph cannot verify the kind of key or signature of the CA {:?}, so it does not \
                 know whether a CA in {list} signed it. A program may accept it",
                tls_testkit::P521_ROOT_NAME
            )
        };

        let report = Case::new().with_file(root).check(&host);
        assert_eq!(report.result, CheckResult::NotRun);
        assert_eq!(report.detail, Some(why("the CA file")));
        assert_eq!((report.signed_by, report.unknown_ca), (None, false));

        let der = CertificateDer::from_pem_slice(root.as_bytes()).expect("a CA");
        let mut case = Case::new();
        case.system = Some(added(der));
        let report = case.check(&host);
        assert_eq!(report.result, CheckResult::NotRun);
        assert_eq!(report.detail, Some(why("the system's list of CAs")));
        assert_eq!((report.system_trusts, report.unknown_ca), (None, false));

        let both = format!("{}{root}", corp.ca_pem());
        for (file, lacks_root) in [(&*both, false), (corp.ca_pem(), true)] {
            let report = Case::new().with_file(file).check(&host);
            assert_eq!(
                (report.result, report.detail),
                (CheckResult::Verified, None)
            );
            assert_eq!(report.lacks_root, lacks_root, "{file}");
        }

        let other = Interceptor::start().expect("start");
        let report = Case::new().trusting(&[&other]).check(&host);
        assert_eq!(report.result, CheckResult::Untrusted);
        assert_eq!(
            report.detail.as_deref(),
            Some("no CA in the CA file signed it")
        );
        assert!(report.unknown_ca);
    }

    /// Without this, the reason is that nobody has the CA, and the user looks for a CA
    /// that this system refuses.
    #[test]
    fn a_ca_that_this_system_refuses_is_the_reason() {
        let server = Interceptor::start().expect("start");
        let host = server.addr().to_string();
        for public in [true, false] {
            let mut case = Case::new();
            if public {
                case.public = [ca(&server)].into_iter().collect();
            }
            case.system = Some(OsCas {
                denied: [ca(&server)].into_iter().collect(),
                ..shipped()
            });
            let report = case.check(&host);
            assert_eq!(report.result, CheckResult::NoBundle);
            let detail = report.detail.expect("why");
            let why = format!(
                "\nthis system refuses the CA {:?} that signed it",
                ca_name(&server)
            );
            assert!(detail.ends_with(&why), "{detail}");
            assert_eq!(
                (report.system_trusts, report.unknown_ca),
                (Some(false), false)
            );
            assert_eq!(report.signed_by, public.then(|| ca(&server)));
            assert_eq!(report.signer_is_public, public);
        }
    }

    #[test]
    fn nobody_there_is_unreachable() {
        let gone = Interceptor::start().expect("start").addr().to_string();
        let report = Case::new().trusting(&[]).check(&gone);
        assert_eq!(report.result, CheckResult::Unreachable);
        let detail = report.detail.expect("why");
        assert!(
            detail.starts_with(&format!("connect to {gone}: ")),
            "{detail}"
        );
    }

    #[test]
    fn a_server_that_never_answers_ends_at_the_limit() {
        let (addr, asked) = answering(None);
        let mut details = Vec::new();
        // On a busy machine, a short limit can end the check before the handshake.
        for limit in [300, 3_000, 30_000].map(Duration::from_millis) {
            let lists = Lists::new(Arc::new(Store(None)));
            let report = check_within(&addr, OwnEnv::new(), lists, limit).expect("a host");
            assert_eq!(report.result, CheckResult::Unreachable);
            let detail = report.detail.expect("why");
            if detail.starts_with("the TLS handshake: no answer within ") {
                let hello = asked.recv_timeout(Duration::from_secs(30));
                assert!(!hello.expect("a ClientHello").is_empty());
                return;
            }
            details.push(detail);
        }
        panic!("no check waited for the handshake: {details:?}");
    }

    #[test]
    fn a_proxy_that_refuses_is_named_without_its_password() {
        let (addr, asked) = answering(Some(
            "HTTP/1.1 407 Proxy Authentication Required\r\nX: y\r\n\r\n",
        ));
        let report = Case::new()
            .trusting(&[])
            .var("HTTPS_PROXY", format!("http://al:s%65cret@{addr}/"))
            .check("example.com");
        assert_eq!(report.result, CheckResult::ProxyRefused);
        assert_eq!(
            report.detail.as_deref(),
            Some("the proxy answered `HTTP/1.1 407 Proxy Authentication Required`")
        );
        assert_eq!(report.proxy, Some(format!("http://{addr}")));
        let json = serde_json::to_string(&report).expect("json");
        assert!(!json.contains("cret") && !json.contains("al:"), "{json}");
        let asked = asked.recv().expect("asked");
        assert!(
            asked.starts_with("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n"),
            "{asked}"
        );
        let auth = STANDARD.encode("al:secret");
        assert!(
            asked.contains(&format!("Proxy-Authorization: Basic {auth}\r\n")),
            "{asked}"
        );
    }

    #[test]
    fn a_proxy_value_that_cannot_be_used_is_not_printed() {
        for value in [
            "https://al:secret@p:1",
            "http://al:secret@:x",
            // Without the escape, `al` parses as the host.
            "http://al:12/secret@p:1",
            "secret://p:1",
        ] {
            let case = Case::new().var("https_proxy", value);
            let report = case.check("example.com");
            assert_eq!(report.result, CheckResult::NotRun, "{value}");
            let detail = report.detail.expect("why");
            assert!(!detail.contains("secret"), "{detail}");
            assert_eq!(report.proxy, None, "{value}");
        }
    }

    #[test]
    fn no_proxy_names_who_is_reached_directly() {
        let server = |host| Server::parse(host).expect("a host");
        let proxied = |env: &[(&str, &str)], host| {
            let env = env.iter().map(|(k, v)| (k.into(), v.into())).collect();
            let proxy = proxy_for(&env, &server(host)).expect("a proxy or none");
            proxy.map(|p| p.server.name)
        };
        let env = |no| [("HTTPS_PROXY", "p:1"), ("NO_PROXY", no)];
        for (no, host, direct) in [
            ("", "a.corp", false),
            ("*", "a.corp", true),
            ("corp", "a.corp", true),
            (".corp", "a.corp", true),
            ("*.corp", "a.corp", true),
            ("x, A.corp", "a.corp", true),
            ("orp", "a.corp", false),
            ("a.corp:8443", "a.corp", false),
            ("a.corp:8443", "a.corp:8443", true),
            ("127.0.0.1", "127.0.0.1", true),
            ("::1", "[::1]", true),
            ("[::1]:443", "[::1]", true),
        ] {
            let through = proxied(&env(no), host);
            assert_eq!(through.is_none(), direct, "{no:?} {host}");
        }
        // The lower case counts first, and a proxy for `http` alone does not.
        let both = [("HTTPS_PROXY", "upper"), ("https_proxy", "lower")];
        assert_eq!(proxied(&both, "a").as_deref(), Some("lower"));
        assert_eq!(proxied(&[("HTTP_PROXY", "p")], "a"), None);
        assert_eq!(proxied(&[("ALL_PROXY", "p")], "a").as_deref(), Some("p"));
    }

    #[test]
    fn a_host_is_a_name_or_an_address_with_a_port() {
        for (host, name, port, shown) in [
            ("example.com", "example.com", 443, "example.com"),
            ("Example.com:8443", "example.com", 8443, "example.com:8443"),
            ("[::1]:8443", "::1", 8443, "[::1]:8443"),
        ] {
            let server = Server::parse(host).expect("a host");
            assert_eq!((server.name.as_str(), server.port), (name, port));
            assert_eq!(server.to_string(), shown);
        }
        for host in [
            "",
            " ",
            "https://example.com",
            "a/b",
            "u@a",
            "a:b",
            "a:99999",
        ] {
            let err = Server::parse(host).expect_err(host);
            assert!(err.to_string().contains("is not a host"), "{err}");
        }
    }

    #[test]
    fn a_report_is_found_between_other_lines() {
        let corp = Interceptor::start().expect("start");
        let report = Case::new()
            .trusting(&[&corp])
            .check(&corp.addr().to_string());
        let printed = format!("welcome\n{}\r\nbye\n", line(&report).expect("a line"));
        assert_eq!(read_report(&printed).expect("a report"), report);
        read_report("welcome\n").expect_err("no report");
    }

    #[test]
    fn only_the_hidden_command_is_taken() {
        let args = |args: &[&str]| parse(args.iter().map(OsString::from));
        assert_eq!(args(&["heph", SUBCOMMAND, "a"]), Some("a".into()));
        assert_eq!(args(&["heph", SUBCOMMAND]), Some("".into()));
        assert_eq!(args(&["heph", "run", SUBCOMMAND]), None);
        assert_eq!(args(&["heph"]), None);
    }
}
