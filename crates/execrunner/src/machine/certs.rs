//! Sets of certificates, and how heph reads them from files that it did not write.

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

/// Whether `der` says that it may sign other certificates: it has the basic
/// constraints extension, with `CA` set to true.
fn says_it_is_a_ca(der: &[u8]) -> bool {
    x509_parser::parse_x509_certificate(der).is_ok_and(|(_, cert)| cert.is_ca())
}

/// What is in the file that a variable names. The variable's name does not say
/// what the file is for.
#[derive(Debug, Clone, Default)]
pub struct NamedFile {
    pub certs: CertSet,
    /// Whether the file says which CAs to trust. A file can also hold a client's
    /// or a server's own certificate, which heph must not replace. That file starts
    /// with a certificate that is no CA, or it has a private key too.
    pub is_ca_list: bool,
}

/// What is in the file at `path`. The result is empty if no file that heph may
/// read is there, or if the file holds no certificate.
///
/// Any other I/O error is an error here, because a later read can succeed. One
/// example is a process that has too many open files.
pub fn read_named(path: &Path) -> anyhow::Result<NamedFile> {
    let bytes = match read_bytes(path) {
        Ok(bytes) => bytes,
        Err(e) if can_pass(&e) => return Err(e),
        Err(_) => return Ok(NamedFile::default()),
    };
    let Ok(certs) = parse(&bytes) else {
        return Ok(NamedFile::default());
    };
    const KEY: &[u8] = b"PRIVATE KEY-----";
    let has_key = bytes.windows(KEY.len()).any(|w| w == KEY);
    Ok(NamedFile {
        // The CAs that signed a certificate can follow it in its file.
        is_ca_list: !has_key && certs.first().is_some_and(|c| says_it_is_a_ca(c)),
        certs: certs.into_iter().collect(),
    })
}

/// Whether a read that failed with `e` can succeed later.
fn can_pass(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    e.downcast_ref::<std::io::Error>().is_some_and(|e| {
        !matches!(
            e.kind(),
            ErrorKind::NotFound
                | ErrorKind::PermissionDenied
                | ErrorKind::NotADirectory
                // A long value that is no path, such as a list of folders.
                | ErrorKind::InvalidFilename
        )
    })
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
    fn certificate(serial: &[u8], extension: Option<&[u8]>) -> CertificateDer<'static> {
        let ed25519 = value(0x30, &[&value(0x06, &[&[0x2b, 0x65, 0x70]])]);
        let no_bits = value(0x03, &[&[0]]);
        let no_name = value(0x30, &[]);
        let date = value(0x17, &[b"260101000000Z"]);
        let extensions = extension.map(|e| value(0xa3, &[&value(0x30, &[&value(0x30, &[e])])]));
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
                &extensions.unwrap_or_default(),
            ],
        );
        CertificateDer::from(value(0x30, &[&to_sign, &ed25519, &no_bits]))
    }

    /// The certificate of a CA, another one for each `n`.
    pub(crate) fn der(n: u8) -> CertificateDer<'static> {
        certificate(&[1, n], Some(&IS_A_CA))
    }

    /// Like [`der`], but for a certificate that is no CA.
    pub(crate) fn leaf(n: u8) -> CertificateDer<'static> {
        certificate(&[1, n], None)
    }

    #[test]
    fn only_the_extension_of_a_certificate_says_that_it_is_a_ca() {
        let says_no = [
            0x06, 0x03, 0x55, 0x1d, 0x13, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0x00,
        ];
        for (cert, is_a_ca) in [
            (der(1), true),
            (leaf(1), false),
            (certificate(&[1], Some(&says_no)), false),
            // The same bytes as in the extension, but in the serial number.
            (certificate(&IS_A_CA, None), false),
            (CertificateDer::from(vec![0x30, 0x02, 0x30, 0x00]), false),
        ] {
            assert_eq!(says_it_is_a_ca(&cert), is_a_ca, "{cert:?}");
        }
    }

    #[test]
    fn a_clients_or_servers_own_certificate_is_no_list_of_cas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x.pem");
        let key = "-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n-----END PRIVATE KEY-----\n";
        for (text, is_ca_list) in [
            (pem(&der(1)), true),
            (pem(&der(1)) + &pem(&leaf(2)), true),
            (pem(&leaf(1)) + &pem(&der(2)), false),
            (pem(&leaf(1)), false),
            (pem(&der(1)) + key, false),
            ("#!/bin/sh\n".to_string(), false),
        ] {
            std::fs::write(&file, &text).expect("write");
            let named = read_named(&file).expect("read");
            assert_eq!(named.is_ca_list, is_ca_list, "{text}");
        }
    }

    #[test]
    fn a_value_that_names_no_file_is_no_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("x");
        std::fs::write(&file, "").expect("write");
        let folders = "/some/folder:".repeat(1000);
        for path in [
            dir.path(),
            &dir.path().join("missing"),
            &file.join("below-a-file"),
            Path::new(&folders),
        ] {
            let named = read_named(path).expect("no failure");
            assert!(!named.is_ca_list, "{}", path.display());
        }
        // A link to itself gives an I/O error on every system.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&link, &link).expect("symlink");
        read_named(&link).expect_err("a failure");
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
