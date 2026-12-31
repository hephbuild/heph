//! Certificates, and reading them from a file that somebody else wrote.

use anyhow::Context as _;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

/// The largest CA file that heph reads. The public list is about 250 KB.
pub const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

pub type Sha = [u8; 32];

pub(crate) fn sha256(bytes: &[u8]) -> Sha {
    Sha256::digest(bytes).into()
}

pub(crate) fn hex(sha: &Sha) -> String {
    use std::fmt::Write as _;
    sha.iter().fold(String::with_capacity(64), |mut out, b| {
        // Writing to a `String` cannot fail.
        _ = write!(out, "{b:02x}");
        out
    })
}

/// Certificates, each once, in an order that depends on nothing but them.
///
/// Cheap to clone and to compare: `id` is a hash of what is in it.
#[derive(Clone)]
pub struct CertSet {
    certs: Arc<BTreeMap<Sha, CertificateDer<'static>>>,
    id: Sha,
}

impl CertSet {
    pub fn id(&self) -> &Sha {
        &self.id
    }

    pub fn is_empty(&self) -> bool {
        self.certs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.certs.len()
    }

    pub fn contains(&self, sha: &Sha) -> bool {
        self.certs.contains_key(sha)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Sha, &CertificateDer<'static>)> {
        self.certs.iter()
    }

    /// What is in either.
    pub fn union(&self, other: &Self) -> Self {
        if other.is_empty() || self.id == other.id {
            return self.clone();
        }
        self.iter()
            .chain(other.iter())
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// What is not in `other`.
    pub fn without(&self, other: &Self) -> Self {
        self.iter()
            .filter(|(sha, _)| !other.contains(sha))
            .map(|(_, c)| c.clone())
            .collect()
    }
}

impl Default for CertSet {
    fn default() -> Self {
        std::iter::empty().collect()
    }
}

impl std::fmt::Debug for CertSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CertSet({} certificates)", self.len())
    }
}

impl PartialEq for CertSet {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl FromIterator<CertificateDer<'static>> for CertSet {
    fn from_iter<I: IntoIterator<Item = CertificateDer<'static>>>(certs: I) -> Self {
        let certs: BTreeMap<Sha, _> = certs.into_iter().map(|c| (sha256(&c), c)).collect();
        let mut id = Sha256::new();
        for sha in certs.keys() {
            id.update(sha);
        }
        Self {
            certs: Arc::new(certs),
            id: id.finalize().into(),
        }
    }
}

/// Whether `der` is one DER value of the shape of a certificate: a sequence that
/// starts with a sequence, with nothing after it.
///
/// Only the shape. Which certificates are acceptable is for the tool that reads
/// the bundle to say, and tools differ: a strict parser here would drop a CA
/// that the tool takes.
fn is_certificate_shaped(der: &[u8]) -> bool {
    let Some((0x30, rest)) = der.split_first().map(|(t, r)| (*t, r)) else {
        return false;
    };
    let Some((&first, rest)) = rest.split_first() else {
        return false;
    };
    let (len, body) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if !(1..=4).contains(&count) {
            return false;
        }
        let Some((bytes, body)) = rest.split_at_checked(count) else {
            return false;
        };
        let len = bytes
            .iter()
            .fold(0usize, |len, b| (len << 8) | usize::from(*b));
        (len, body)
    };
    len == body.len() && body.first() == Some(&0x30)
}

/// The certificates in `bytes`: PEM, with whatever else is around them, or one
/// DER certificate. Only certificates are taken, so a private key in the same
/// file goes nowhere.
pub fn parse(bytes: &[u8]) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    if is_certificate_shaped(bytes) {
        return Ok(vec![CertificateDer::from(bytes.to_vec())]);
    }
    let mut certs = Vec::new();
    for cert in CertificateDer::pem_slice_iter(bytes) {
        let cert = cert.map_err(|e| anyhow::anyhow!("not a PEM file: {e}"))?;
        anyhow::ensure!(
            is_certificate_shaped(&cert),
            "a CERTIFICATE block holds no certificate"
        );
        certs.push(cert);
    }
    anyhow::ensure!(!certs.is_empty(), "there is no certificate in it");
    Ok(certs)
}

/// Whether `der` says that it may sign others: the basic constraints extension,
/// with CA true.
fn says_it_is_a_ca(der: &[u8]) -> bool {
    const BASIC_CONSTRAINTS: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x13];
    const TRUE: [u8; 3] = [0x01, 0x01, 0xff];
    der.windows(BASIC_CONSTRAINTS.len())
        .position(|w| w == BASIC_CONSTRAINTS)
        .and_then(|at| der.get(at + BASIC_CONSTRAINTS.len()..))
        // Marked critical, or not.
        .map(|rest| rest.strip_prefix(&TRUE).unwrap_or(rest))
        .is_some_and(|value| match value {
            [0x04, _, 0x30, _, value @ ..] => value.starts_with(&TRUE),
            _ => false,
        })
}

/// The file that a variable names, of which nothing else is known.
#[derive(Debug, Clone, Default)]
pub struct NamedFile {
    pub certs: CertSet,
    /// It is there to say whom to trust. A client's own certificate is in a file
    /// of certificates too, and must stay what it is: that one is no CA, or has
    /// its key beside it.
    pub is_ca_list: bool,
}

/// What is in the file at `path`: nothing, if it holds no certificate.
pub fn read_named(path: &Path) -> NamedFile {
    let Ok(bytes) = read_bytes(path) else {
        return NamedFile::default();
    };
    let Ok(certs) = parse(&bytes) else {
        return NamedFile::default();
    };
    const KEY: &[u8] = b"PRIVATE KEY-----";
    let has_key = bytes.windows(KEY.len()).any(|w| w == KEY);
    NamedFile {
        is_ca_list: !has_key && certs.iter().any(|c| says_it_is_a_ca(c)),
        certs: certs.into_iter().collect(),
    }
}

/// The certificates in the file at `path`, which has to be absolute, a regular
/// file, and at most [`MAX_SOURCE_BYTES`].
pub fn read_source(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    parse(&read_bytes(path)?)
}

fn read_bytes(path: &Path) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(path.is_absolute(), "its path is relative");
    // Before the open, which a pipe would block.
    let meta = std::fs::metadata(path).context("inspect it")?;
    anyhow::ensure!(meta.is_file(), "it is not a regular file");
    let file = std::fs::File::open(path).context("open it")?;
    let mut bytes = Vec::new();
    // One more than allowed, whatever the size said: the file can grow.
    file.take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("read it")?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_SOURCE_BYTES,
        "it is larger than {} MiB",
        MAX_SOURCE_BYTES / (1024 * 1024)
    );
    Ok(bytes)
}

/// [`read_source`], and with a warning, nothing from a file that heph skips.
/// `named_by` says who names it.
pub fn read_source_or_skip(named_by: &str, path: &Path) -> Vec<CertificateDer<'static>> {
    read_source(path).unwrap_or_else(|e| {
        tracing::warn!(
            path = %path.display(),
            named_by,
            reason = %format!("{e:#}"),
            "skipped a CA file"
        );
        Vec::new()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::Engine as _;

    /// Bytes of the shape of a CA's certificate, that differ by `n`.
    pub(crate) fn der(n: u8) -> CertificateDer<'static> {
        let mut der = vec![0x30, 0x14, 0x30, 0x12, 0x02, 0x01, n];
        der.extend([0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff]);
        der.extend([0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff]);
        CertificateDer::from(der)
    }

    /// Like [`der`], of a certificate that is no CA.
    pub(crate) fn leaf(n: u8) -> CertificateDer<'static> {
        CertificateDer::from(vec![0x30, 0x05, 0x30, 0x03, 0x02, 0x01, n])
    }

    #[test]
    fn a_clients_own_certificate_is_no_list_of_cas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x.pem");
        let key = "-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n-----END PRIVATE KEY-----\n";
        for (text, is_ca_list) in [
            (pem(&der(1)), true),
            (pem(&leaf(1)) + &pem(&der(2)), true),
            (pem(&leaf(1)), false),
            (pem(&der(1)) + key, false),
            ("#!/bin/sh\n".to_string(), false),
        ] {
            std::fs::write(&file, &text).expect("write");
            assert_eq!(read_named(&file).is_ca_list, is_ca_list, "{text}");
        }
        assert!(!read_named(dir.path()).is_ca_list);
    }

    pub(crate) fn pem(cert: &[u8]) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(cert);
        format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n")
    }

    #[test]
    fn only_certificates_are_taken_from_a_file_that_holds_a_key() {
        let file = format!(
            "# a comment\n-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n-----END PRIVATE KEY-----\n{}{}",
            pem(&der(1)),
            pem(&der(2))
        );
        assert_eq!(parse(file.as_bytes()).expect("parse"), [der(1), der(2)]);
    }

    #[test]
    fn crlf_and_der_are_read() {
        let crlf = pem(&der(1)).replace('\n', "\r\n");
        assert_eq!(parse(crlf.as_bytes()).expect("crlf"), [der(1)]);
        assert_eq!(parse(&der(3)).expect("der"), [der(3)]);
    }

    #[test]
    fn what_holds_no_certificate_is_refused() {
        let truncated = CertificateDer::from(vec![0x30, 0x09, 0x30, 0x03]);
        for bad in [
            Vec::new(),
            b"hello".to_vec(),
            pem(b"not der").into_bytes(),
            pem(&truncated).into_bytes(),
            b"-----BEGIN CERTIFICATE-----\nMAUwAwIB\n".to_vec(),
        ] {
            assert!(parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_set_holds_each_once_and_does_not_depend_on_the_order() {
        let one: CertSet = [der(1), der(2), der(1)].into_iter().collect();
        let other: CertSet = [der(2), der(1)].into_iter().collect();
        assert_eq!(one.len(), 2);
        assert_eq!(one, other);
        assert_eq!(
            one.without(&[der(1)].into_iter().collect()),
            [der(2)].into_iter().collect()
        );
    }

    #[test]
    fn a_source_that_is_no_small_regular_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let good = dir.path().join("good.pem");
        std::fs::write(&good, pem(&der(1))).expect("write");
        assert_eq!(read_source(&good).expect("good"), [der(1)]);

        let large = dir.path().join("large.pem");
        std::fs::write(&large, pem(&der(1))).expect("write");
        std::fs::File::options()
            .write(true)
            .open(&large)
            .and_then(|f| f.set_len(MAX_SOURCE_BYTES + 1))
            .expect("grow");

        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());

        for (path, why) in [
            (Path::new("good.pem"), "relative"),
            (dir.path(), "regular file"),
            (&pipe, "regular file"),
            (&large, "larger"),
        ] {
            let e = format!("{:#}", read_source(path).expect_err("refused"));
            assert!(e.contains(why), "{path:?}: {e}");
        }
    }
}
