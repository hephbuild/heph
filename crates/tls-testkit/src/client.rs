//! A program that verifies a server as many tools do. It trusts the CAs in the file
//! that `SSL_CERT_FILE` names, or without that variable the machine's own CAs.
//!
//! Test targets run it in place of `curl`. Not every machine has `curl`, and the
//! `curl` of macOS reads other variables than most builds of it.

use crate::LIMIT;
use anyhow::Context as _;
use rustls::crypto::ring;
use rustls::pki_types::ServerName;
use rustls::{CertificateError, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

/// Whether a client trusts the certificate of a server.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The certificate verifies. Holds what the server sent.
    Trusted(String),
    /// The certificate does not verify, for this reason.
    Untrusted(String),
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Trusted(said) => write!(f, "trusted: {said}"),
            Self::Untrusted(why) => write!(f, "untrusted: {why}"),
        }
    }
}

/// Connect to `addr` and verify that it is the server `name`, with the CAs
/// `roots`. A connection that fails for another reason than the certificate is an
/// error, so that a test cannot confuse the two.
pub fn connect(addr: SocketAddr, name: &str, roots: RootCertStore) -> anyhow::Result<Verdict> {
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .context("choose the TLS versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(name.to_string()).context("the server's name")?;
    let socket = TcpStream::connect(addr).with_context(|| format!("connect to {addr}"))?;
    socket.set_read_timeout(Some(LIMIT))?;
    socket.set_write_timeout(Some(LIMIT))?;
    let tls = ClientConnection::new(Arc::new(config), name).context("start TLS")?;
    let mut said = String::new();
    match StreamOwned::new(tls, socket).read_to_string(&mut said) {
        Ok(_) => Ok(Verdict::Trusted(said)),
        Err(e) => match e.get_ref().and_then(|e| e.downcast_ref()) {
            Some(rustls::Error::InvalidCertificate(why)) => Ok(Verdict::Untrusted(match why {
                CertificateError::UnknownIssuer => "UnknownIssuer".to_string(),
                other => format!("{other:?}"),
            })),
            _ => Err(e).context("talk to the server"),
        },
    }
}

/// The program. Its arguments are `<address> <server name>`, and it prints the
/// [`Verdict`].
pub fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().context("no address")?;
    let addr = addr.parse().with_context(|| format!("address {addr}"))?;
    let name = args.next().context("no server name")?;
    let mut roots = RootCertStore::empty();
    // Like most tools, this ignores CAs that it cannot read.
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    #[expect(clippy::print_stdout, reason = "the program's output")]
    {
        println!("{}", connect(addr, &name, roots)?);
    }
    Ok(())
}
