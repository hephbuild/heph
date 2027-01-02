//! Sets of certificates, and how heph reads them from files that it did not write.

use anyhow::Context as _;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The largest CA file that heph reads. The public list is about 250 KB.
pub const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

pub type Sha = [u8; 32];

pub fn sha256(bytes: &[u8]) -> Sha {
    Sha256::digest(bytes).into()
}

pub fn hex(sha: &Sha) -> String {
    use std::fmt::Write as _;
    sha.iter().fold(String::with_capacity(64), |mut out, b| {
        // Writing to a `String` cannot fail.
        _ = write!(out, "{b:02x}");
        out
    })
}

/// A set of certificates, whose order depends only on the certificates.
///
/// It is cheap to clone and to compare, because `id` is a hash of its content.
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

    /// The certificates that are in one of the two sets, or in both.
    pub fn union(&self, other: &Self) -> Self {
        if other.is_empty() || self.id == other.id {
            return self.clone();
        }
        self.iter()
            .chain(other.iter())
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// The certificates that are not in `other`.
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
/// This checks only the shape. The tool that reads the bundle decides which
/// certificates it accepts, and tools differ. A strict parser here would drop a
/// CA that a tool accepts.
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

/// The certificates in `bytes`, which are PEM with any other text around it, or
/// one DER certificate. This takes only certificates, so a private key in the
/// same file is not copied.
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

/// The certificates in the file at `path`. The path must be absolute. The file
/// must be a regular file of at most [`MAX_SOURCE_BYTES`].
pub fn read_source(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    parse(&read_bytes(path)?)
}

fn read_bytes(path: &Path) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(path.is_absolute(), "its path is relative");
    // This check comes before the open, because opening a pipe can block.
    let meta = std::fs::metadata(path).context("inspect it")?;
    anyhow::ensure!(meta.is_file(), "it is not a regular file");
    let file = std::fs::File::open(path).context("open it")?;
    let mut bytes = Vec::new();
    // One byte more than the limit shows that a file is too large. The size in
    // `meta` is not enough, because the file can grow.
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

/// Like [`read_source`], but a failure is a warning and gives no certificates.
/// `named_by` says in the warning who names the file.
///
/// heph's commands and its own downloads can read the same file. Only the first
/// failure of each `named_by` and `path` is a warning.
pub fn read_source_or_skip(named_by: &str, path: &Path) -> Vec<CertificateDer<'static>> {
    static WARNED: Mutex<BTreeSet<(String, PathBuf)>> = Mutex::new(BTreeSet::new());
    read_source(path).unwrap_or_else(|e| {
        let is_new = WARNED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((named_by.to_string(), path.to_path_buf()));
        if is_new {
            tracing::warn!(
                path = %path.display(),
                named_by,
                reason = %format!("{e:#}"),
                "skipped a CA file"
            );
        }
        Vec::new()
    })
}

/// Certificates for tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::CertificateDer;
    use base64::Engine as _;

    /// The basic constraints extension of a CA, without its outer sequence.
    const IS_A_CA: [u8; 15] = [
        0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff,
    ];

    /// A DER value. Its length has one byte, so `parts` has less than 128.
    fn value(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        assert!(body.len() < 0x80, "{} bytes", body.len());
        let len = u8::try_from(body.len()).expect("one byte");
        [vec![tag, len], body].concat()
    }

    /// The smallest certificate that a parser accepts. Nobody signed it.
    fn certificate(serial: &[u8], extension: &[u8]) -> CertificateDer<'static> {
        let ed25519 = value(0x30, &[&value(0x06, &[&[0x2b, 0x65, 0x70]])]);
        let no_bits = value(0x03, &[&[0]]);
        let no_name = value(0x30, &[]);
        let date = value(0x17, &[b"260101000000Z"]);
        let extensions = value(0xa3, &[&value(0x30, &[&value(0x30, &[extension])])]);
        let to_sign = value(
            0x30,
            &[
                &value(0xa0, &[&value(0x02, &[&[2]])]),
                &value(0x02, &[serial]),
                &ed25519,
                &no_name,
                &value(0x30, &[&date, &date]),
                &no_name,
                &value(0x30, &[&ed25519, &no_bits]),
                &extensions,
            ],
        );
        CertificateDer::from(value(0x30, &[&to_sign, &ed25519, &no_bits]))
    }

    /// The certificate of a CA, another one for each `n`.
    pub fn der(n: u8) -> CertificateDer<'static> {
        certificate(&[1, n], &IS_A_CA)
    }

    pub fn pem(cert: &[u8]) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(cert);
        format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{der, pem};
    use super::*;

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
