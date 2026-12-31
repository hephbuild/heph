//! A program that verifies a server as many tools do: against the file that
//! `SSL_CERT_FILE` names, and without it against the machine's own CAs.
//!
//! It is what a target runs in place of `curl`, which not every machine has, and
//! of which the one that macOS ships and the others read different variables.

use crate::LIMIT;
use anyhow::Context as _;
use rustls::crypto::ring;
use rustls::pki_types::ServerName;
use rustls::{CertificateError, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

/// What came of a connection to a server that is there.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Its certificate verifies, and it said this.
    Trusted(String),
    /// It does not, and why.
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

/// Connect to `addr` as to the server `name`, trusting `roots`. An error is
/// anything but a verdict on the certificate, so that a test cannot take a
/// connection that failed for one that was refused.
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

/// The program: `<address> <server name>`, and the [`Verdict`] on stdout.
pub fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().context("no address")?;
    let addr = addr.parse().with_context(|| format!("address {addr}"))?;
    let name = args.next().context("no server name")?;
    let mut roots = RootCertStore::empty();
    // Those that cannot be read are missing, as for any tool.
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    #[expect(clippy::print_stdout, reason = "the program's output")]
    {
        println!("{}", connect(addr, &name, roots)?);
    }
    Ok(())
}
