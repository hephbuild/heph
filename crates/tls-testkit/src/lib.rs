//! For tests: a server that intercepts TLS, as a company network does, and a
//! client that connects to it. The tests need no network and no `curl`, and the
//! repository holds no CA key.

pub mod client;

use anyhow::Context as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P384_SHA384, PKCS_RSA_SHA256, PublicKeyData, SanType,
    SignatureAlgorithm, SigningKey,
};
use rustls::crypto::{CryptoProvider, ring};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ServerConfig, ServerConnection, Stream};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// What the interceptor sends to a client that trusts it.
pub const GREETING: &str = "intercepted";

/// How long a peer may be silent, so that no test hangs on one.
pub(crate) const LIMIT: Duration = Duration::from_secs(30);

/// Answers TLS on a port of `127.0.0.1` for whatever server a client asks for,
/// with a certificate of its own CA. The CA is new for each interceptor.
#[derive(Debug)]
pub struct Interceptor {
    ca_pem: String,
    root_pem: Option<String>,
    addr: SocketAddr,
    shared: Arc<Shared>,
    accepting: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    trusted: AtomicU32,
    refused: AtomicU32,
    /// The body of an HTTP answer. Without it, a client gets [`GREETING`] and sends
    /// nothing.
    http_body: Option<String>,
}

/// How the certificates of an [`Interceptor`] differ from the usual ones.
#[derive(Debug, Clone, Default)]
pub struct Certs {
    /// The common name of the CA, for two CAs with one name. By default the name
    /// has the port, so that it is unique.
    pub ca_name: Option<String>,
    /// The CA's certificate expired in 2001.
    pub ca_expired: bool,
    /// The server's certificate expired in 2001.
    pub server_expired: bool,
    /// A root signed the CA ([`Interceptor::root_pem`]). The server sends its own
    /// certificate and the CA, but not the root.
    pub below_root: bool,
    /// As `below_root`, but the root is [`P521_ROOT_PEM`], with a key on the curve P-521.
    pub p521_root: bool,
    /// The server sends the CA as its own certificate. It is for `127.0.0.1` only.
    pub server_is_ca: bool,
}

fn ca_params(name: String) -> CertificateParams {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.distinguished_name = DistinguishedName::new();
    ca.distinguished_name.push(DnType::CommonName, name);
    ca
}

/// Check that the client in `request` trusts a CA that only `SSL_CERT_FILE` names.
/// `request` gets the address of an [`Interceptor`] and sends it an HTTPS request,
/// whose answer does not matter.
///
/// heph reads the variable once for each process. So this runs the test `test` again
/// in a child process that has the variable, and only the child calls `request`.
/// `test` is the whole path of the calling test, as `module_path!()` gives it.
///
/// On Linux, rustls itself reads the variable too. So only macOS shows that the client
/// has heph's roots.
pub fn check_ca_variable(test: &str, request: impl FnOnce(SocketAddr)) -> anyhow::Result<()> {
    const SERVER: &str = "TLS_TESTKIT_SERVER";
    if let Ok(server) = std::env::var(SERVER) {
        request(server.parse().context("the address of the server")?);
        return Ok(());
    }
    let server = Interceptor::start_http("{}")?;
    let mut ca = tempfile::NamedTempFile::new().context("make the CA file")?;
    ca.write_all(server.ca_pem().as_bytes())
        .context("write the CA file")?;
    // The names of tests do not have the name of their crate.
    let (_, test) = test.split_once("::").context("a path with its crate")?;
    let child = std::process::Command::new(std::env::current_exe().context("this program")?)
        .args(["--exact", test, "--nocapture"])
        .env(SERVER, server.addr().to_string())
        .env("SSL_CERT_FILE", ca.path())
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .context("run the test again")?;
    let said = String::from_utf8_lossy(&child.stdout);
    let errors = String::from_utf8_lossy(&child.stderr);
    anyhow::ensure!(child.status.success(), "{test} failed: {said}{errors}");
    anyhow::ensure!(
        server.trusted() > 0,
        "the client does not trust the CA: {said}{errors}"
    );
    Ok(())
}

/// A CA called `name` with an RSA key, in PEM. The key is only a number in the right
/// format: nothing can sign with it.
pub fn rsa_ca_pem(name: &str) -> anyhow::Result<String> {
    struct RsaKey(Vec<u8>);

    impl PublicKeyData for RsaKey {
        fn der_bytes(&self) -> &[u8] {
            &self.0
        }

        fn algorithm(&self) -> &'static SignatureAlgorithm {
            &PKCS_RSA_SHA256
        }
    }

    // A sequence of two integers: a modulus of 2048 bits, and the exponent 65537.
    let mut key = vec![0x30, 0x82, 0x01, 0x0a, 0x02, 0x82, 0x01, 0x01, 0x00];
    key.extend([0xff; 256]);
    key.extend([0x02, 0x03, 0x01, 0x00, 0x01]);

    let ca = ca_params(name.to_string());
    let signer = KeyPair::generate().context("make a key to sign with")?;
    let issuer = Issuer::new(ca.clone(), signer);
    let ca = ca.signed_by(&RsaKey(key), &issuer);
    Ok(ca.context("make the CA")?.pem())
}

/// The common name of [`P521_ROOT_PEM`].
pub const P521_ROOT_NAME: &str = "heph test P-521 root";

/// A root with a key on the curve P-521, which the `ring` library cannot make or
/// verify. It is valid until December 2126. Its key was deleted. This command made it:
///
/// ```text
/// openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-521 -nodes -days 36500 \
///   -subj '/CN=heph test P-521 root' -addext 'basicConstraints=critical,CA:TRUE' \
///   -addext 'keyUsage=critical,keyCertSign,cRLSign' -keyout key.pem -out p521_root.pem
/// ```
pub const P521_ROOT_PEM: &str = include_str!("p521_root.pem");

/// Stands for the key of [`P521_ROOT_PEM`]. Its signatures are only numbers in the
/// right format, so a client that can verify P-521 refuses them.
struct P521Key;

impl PublicKeyData for P521Key {
    fn der_bytes(&self) -> &[u8] {
        &[]
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P384_SHA384
    }
}

impl SigningKey for P521Key {
    fn sign(&self, _: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        // A sequence of two integers.
        Ok(vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01])
    }
}

fn expire(cert: &mut CertificateParams) {
    cert.not_before = rcgen::date_time_ymd(2000, 1, 1);
    cert.not_after = rcgen::date_time_ymd(2001, 1, 1);
}

impl Interceptor {
    pub fn start() -> anyhow::Result<Self> {
        Self::start_with(Certs::default())
    }

    /// As [`Self::start`], but it answers each HTTP request with `body`.
    pub fn start_http(body: &str) -> anyhow::Result<Self> {
        Self::start_answering(Certs::default(), Some(body.to_string()))
    }

    pub fn start_with(certs: Certs) -> anyhow::Result<Self> {
        Self::start_answering(certs, None)
    }

    fn start_answering(certs: Certs, http_body: Option<String>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("listen")?;
        let addr = listener.local_addr().context("the port")?;

        let key = KeyPair::generate().context("make the CA's key")?;
        // A client finds an issuer by its name. If two CAs had the same name, the
        // client would report a bad signature and not an unknown issuer.
        let name = certs
            .ca_name
            .unwrap_or_else(|| format!("heph test interceptor {}", addr.port()));
        let mut ca = ca_params(name);
        if certs.ca_expired {
            expire(&mut ca);
        }
        if certs.server_is_ca {
            let address = SanType::IpAddress(Ipv4Addr::LOCALHOST.into());
            ca.subject_alt_names.push(address);
        }
        let below_root = certs.below_root || certs.p521_root;
        let (ca_cert, root_pem) = if certs.p521_root {
            let root = Issuer::new(ca_params(P521_ROOT_NAME.to_string()), P521Key);
            (ca.signed_by(&key, &root), Some(P521_ROOT_PEM.to_string()))
        } else if below_root {
            let root = ca_params(format!("heph test root {}", addr.port()));
            let root_key = KeyPair::generate().context("make the root's key")?;
            let root_pem = root.self_signed(&root_key).context("make the root")?.pem();
            let ca_cert = ca.signed_by(&key, &Issuer::new(root, root_key));
            (ca_cert, Some(root_pem))
        } else {
            (ca.self_signed(&key), None)
        };
        let ca_cert = ca_cert.context("make the CA")?;
        let ca_pem = ca_cert.pem();

        let provider = Arc::new(ring::default_provider());
        let serves = if certs.server_is_ca {
            let chain = vec![ca_cert.der().clone()];
            let ca = certified(chain, &key, &provider).context("serve the CA")?;
            Serves::Ca(Arc::new(ca))
        } else if below_root {
            Serves::New(vec![ca_cert.der().clone()])
        } else {
            Serves::New(Vec::new())
        };
        let mint = Mint {
            serves,
            ca: Issuer::new(ca, key),
            expired: certs.server_expired,
            provider: Arc::clone(&provider),
        };
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("choose the TLS versions")?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(mint));
        let config = Arc::new(config);

        let shared = Arc::new(Shared {
            http_body,
            ..Shared::default()
        });
        let accepting = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                for socket in listener.incoming() {
                    if shared.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(socket) = socket else { continue };
                    let (config, shared) = (Arc::clone(&config), Arc::clone(&shared));
                    std::thread::spawn(move || {
                        // `greet` counts a client before it sends the greeting, so
                        // a client that has the greeting is in the count.
                        if greet(config, socket, &shared).is_err() {
                            shared.refused.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            }
        });
        Ok(Self {
            ca_pem,
            root_pem,
            addr,
            shared,
            accepting: Some(accepting),
        })
    }

    /// The CA's certificate, which an admin would add to the machine.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// The root that signed the CA, with [`Certs::below_root`].
    pub fn root_pem(&self) -> Option<&str> {
        self.root_pem.as_deref()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// How many clients accepted its certificate. The count is exact for clients that
    /// read the greeting. See [`Self::wait_trusted`] for the others.
    pub fn trusted(&self) -> u32 {
        self.shared.trusted.load(Ordering::SeqCst)
    }

    /// [`Self::trusted`], after a wait until it is at least `count`. A client that
    /// ends right after the handshake can be faster than the server's count.
    pub fn wait_trusted(&self, count: u32) -> u32 {
        let ends = std::time::Instant::now() + LIMIT;
        while self.trusted() < count && std::time::Instant::now() < ends {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.trusted()
    }

    /// How many clients connected but did not complete the exchange. The count can
    /// rise after the client has ended.
    pub fn refused(&self) -> u32 {
        self.shared.refused.load(Ordering::SeqCst)
    }
}

impl Drop for Interceptor {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wakes the thread, which waits for a connection.
        if TcpStream::connect(self.addr).is_ok()
            && let Some(accepting) = self.accepting.take()
        {
            _ = accepting.join();
        }
    }
}

fn greet(config: Arc<ServerConfig>, mut socket: TcpStream, shared: &Shared) -> anyhow::Result<()> {
    socket.set_read_timeout(Some(LIMIT))?;
    socket.set_write_timeout(Some(LIMIT))?;
    let mut tls = ServerConnection::new(config)?;
    while tls.is_handshaking() {
        tls.complete_io(&mut socket)?;
    }
    shared.trusted.fetch_add(1, Ordering::SeqCst);
    let mut stream = Stream::new(&mut tls, &mut socket);
    match &shared.http_body {
        None => stream.write_all(GREETING.as_bytes())?,
        Some(body) => {
            let mut lines = BufReader::new(&mut stream).lines();
            // An empty line ends the head of a request.
            while !lines.next().context("the request ended early")??.is_empty() {}
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )?;
        }
    }
    tls.send_close_notify();
    tls.complete_io(&mut socket)?;
    Ok(())
}

fn certified(
    chain: Vec<CertificateDer<'static>>,
    key: &KeyPair,
    provider: &CryptoProvider,
) -> anyhow::Result<CertifiedKey> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    Ok(CertifiedKey::from_der(chain, key, provider)?)
}

/// What a [`Mint`] gives to a client.
enum Serves {
    /// A new certificate, and then these.
    New(Vec<CertificateDer<'static>>),
    /// The CA itself.
    Ca(Arc<CertifiedKey>),
}

/// Makes a certificate for the server that a client names.
struct Mint {
    serves: Serves,
    ca: Issuer<'static, KeyPair>,
    expired: bool,
    provider: Arc<CryptoProvider>,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Mint")
    }
}

impl Mint {
    fn mint(&self, server: &str) -> anyhow::Result<Arc<CertifiedKey>> {
        let others = match &self.serves {
            Serves::New(others) => others,
            Serves::Ca(ca) => return Ok(Arc::clone(ca)),
        };
        let key = KeyPair::generate()?;
        let mut cert = CertificateParams::new([server.to_string()])?;
        if self.expired {
            expire(&mut cert);
        }
        let cert = cert.signed_by(&key, &self.ca)?;
        let chain = std::iter::once(cert.der()).chain(others).cloned().collect();
        certified(chain, &key, &self.provider).map(Arc::new)
    }
}

impl ResolvesServerCert for Mint {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // A client that connects to an address names no server.
        let server = hello.server_name().unwrap_or("127.0.0.1");
        self.mint(server).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Verdict, connect};
    use rustls::RootCertStore;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;

    fn roots(of: &[&Interceptor]) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        for i in of {
            let ca = CertificateDer::from_pem_slice(i.ca_pem().as_bytes()).expect("a CA");
            roots.add(ca).expect("add the CA");
        }
        roots
    }

    #[test]
    fn a_client_gets_the_greeting_only_if_it_trusts_this_ca() {
        let one = Interceptor::start().expect("start");
        let two = Interceptor::start().expect("start");
        for server in ["example.com", "127.0.0.1"] {
            let got = connect(one.addr(), server, roots(&[&two, &one])).expect("connect");
            assert_eq!(got, Verdict::Trusted(GREETING.to_string()));
            let got = connect(one.addr(), server, roots(&[&two])).expect("connect");
            assert_eq!(got, Verdict::Untrusted("UnknownIssuer".to_string()));
        }
        assert_eq!((one.trusted(), two.trusted()), (2, 0));
    }

    #[test]
    fn a_client_that_trusts_only_the_root_gets_the_ca_from_the_server() {
        let certs = Certs {
            below_root: true,
            ..Certs::default()
        };
        let server = Interceptor::start_with(certs).expect("start");
        let root = server.root_pem().expect("a root");
        let root = CertificateDer::from_pem_slice(root.as_bytes()).expect("a CA");
        let mut roots = RootCertStore::empty();
        roots.add(root).expect("add the root");
        let got = connect(server.addr(), "example.com", roots).expect("connect");
        assert_eq!(got, Verdict::Trusted(GREETING.to_string()));
    }

    #[test]
    fn a_failed_connection_is_an_error_and_no_verdict() {
        let gone = Interceptor::start().expect("start").addr();
        connect(gone, "example.com", RootCertStore::empty()).expect_err("no server listens");
    }
}
