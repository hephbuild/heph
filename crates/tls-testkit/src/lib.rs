//! For tests: a server that intercepts TLS, as a company network does, and a
//! client that connects to it. The tests need no network and no `curl`, and the
//! repository holds no CA key.

pub mod client;

use anyhow::Context as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::crypto::{CryptoProvider, ring};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ServerConfig, ServerConnection, Stream};
use std::io::Write as _;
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
    addr: SocketAddr,
    shared: Arc<Shared>,
    accepting: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    trusted: AtomicU32,
    refused: AtomicU32,
}

impl Interceptor {
    pub fn start() -> anyhow::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("listen")?;
        let addr = listener.local_addr().context("the port")?;

        let key = KeyPair::generate().context("make the CA's key")?;
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        // A client finds an issuer by its name. If two CAs had the same name, the
        // client would report a bad signature and not an unknown issuer.
        let name = format!("heph test interceptor {}", addr.port());
        ca.distinguished_name = DistinguishedName::new();
        ca.distinguished_name.push(DnType::CommonName, name);
        let ca_pem = ca.self_signed(&key).context("make the CA")?.pem();

        let provider = Arc::new(ring::default_provider());
        let mint = Mint {
            ca: Issuer::new(ca, key),
            provider: Arc::clone(&provider),
        };
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("choose the TLS versions")?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(mint));
        let config = Arc::new(config);

        let shared = Arc::new(Shared::default());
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
                        if greet(config, socket, &shared.trusted).is_err() {
                            shared.refused.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            }
        });
        Ok(Self {
            ca_pem,
            addr,
            shared,
            accepting: Some(accepting),
        })
    }

    /// The CA's certificate, which an admin would add to the machine.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// How many clients accepted its certificate.
    pub fn trusted(&self) -> u32 {
        self.shared.trusted.load(Ordering::SeqCst)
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

fn greet(
    config: Arc<ServerConfig>,
    mut socket: TcpStream,
    trusted: &AtomicU32,
) -> anyhow::Result<()> {
    socket.set_read_timeout(Some(LIMIT))?;
    socket.set_write_timeout(Some(LIMIT))?;
    let mut tls = ServerConnection::new(config)?;
    while tls.is_handshaking() {
        tls.complete_io(&mut socket)?;
    }
    trusted.fetch_add(1, Ordering::SeqCst);
    Stream::new(&mut tls, &mut socket).write_all(GREETING.as_bytes())?;
    tls.send_close_notify();
    tls.complete_io(&mut socket)?;
    Ok(())
}

/// Makes a certificate for the server that a client names.
struct Mint {
    ca: Issuer<'static, KeyPair>,
    provider: Arc<CryptoProvider>,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Mint")
    }
}

impl Mint {
    fn mint(&self, server: &str) -> anyhow::Result<CertifiedKey> {
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new([server.to_string()])?.signed_by(&key, &self.ca)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        Ok(CertifiedKey::from_der(
            vec![cert.der().clone()],
            key,
            &self.provider,
        )?)
    }
}

impl ResolvesServerCert for Mint {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // A client that connects to an address names no server.
        let server = hello.server_name().unwrap_or("127.0.0.1");
        self.mint(server).ok().map(Arc::new)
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
    fn a_failed_connection_is_an_error_and_no_verdict() {
        let gone = Interceptor::start().expect("start").addr();
        connect(gone, "example.com", RootCertStore::empty()).expect_err("no server listens");
    }
}
