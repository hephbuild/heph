//! Which CAs a check accepts, and whether one of them signed what a server sent.

use anyhow::Context as _;
use hexecrunner::machine::certs::{CertSet, read_source};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use x509_parser::asn1_rs::{Any, FromDer as _, Oid, oid};
use x509_parser::certificate::X509Certificate;
use x509_parser::time::ASN1Time;
use x509_parser::x509::AlgorithmIdentifier;

use super::{Lists, is_ca, name, names, printable};

/// What a [`Trust`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum List {
    /// The file that `SSL_CERT_FILE` names.
    File,
    /// The public CAs of [`Lists`].
    Public,
    /// The CAs that the system trusts.
    System,
}

impl std::fmt::Display for List {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::File => "the CA file",
            Self::Public => "the list of public CAs",
            Self::System => "the system's list of CAs",
        })
    }
}

/// A list of CAs that a check accepts.
#[derive(Debug)]
pub(super) struct Trust {
    list: List,
    valid: CertSet,
    /// Those that are expired or not valid yet. rustls does not look at the dates
    /// of a CA, but other TLS libraries do, and refuse it.
    outdated: CertSet,
    /// Those that this system refuses. They are not accepted.
    denied: CertSet,
    /// `None` when rustls can use no CA of the list. An error is why the list
    /// cannot be read.
    verifier: Result<Option<Arc<WebPkiServerVerifier>>, String>,
}

/// What a [`Trust`] knows about the CA that signed the certificates of a server.
#[derive(Debug)]
enum Signer {
    /// This CA of the list signed them.
    Known(CertificateDer<'static>),
    /// This CA signed them, and this system refuses it.
    Denied(CertificateDer<'static>),
    /// The CA with this name can have signed them, but rustls has no algorithm to
    /// verify its key or signature.
    Unverifiable(String),
}

/// What a [`Trust`] says about the certificates of a server.
#[derive(Debug)]
pub(super) struct Verdict {
    pub(super) list: List,
    /// A CA of the list. A public CA counts also if this system refuses it.
    pub(super) signed_by: Option<CertificateDer<'static>>,
    /// The list can be read, and no CA in it signed the certificates.
    pub(super) unknown_ca: bool,
    /// heph cannot tell whether a CA of the list signed the certificates: see
    /// [`Signer::Unverifiable`].
    pub(super) unverifiable: bool,
    /// The list is a file that accepts the certificates, with the CA that signed
    /// them but not the root CA above it. Other TLS libraries can want the root.
    pub(super) lacks_root: bool,
    /// Whether a program that uses the list trusts the certificates. `None` if the
    /// list cannot be read, if `unverifiable`, or if [`refused_as_ca`].
    pub(super) trusts: Option<bool>,
    pub(super) unreadable: bool,
    /// An error is for rustls, and for a person.
    pub(super) accepts: Result<(), (rustls::Error, String)>,
}

impl Trust {
    fn new(
        list: List,
        cas: anyhow::Result<CertSet>,
        denied: CertSet,
        provider: &Arc<CryptoProvider>,
    ) -> Self {
        let (cas, unreadable) = match cas {
            Ok(cas) => (cas, None),
            Err(e) => (CertSet::default(), Some(format!("{e:#}"))),
        };
        let old: CertSet = cas
            .iter()
            .filter(|(_, ca)| outdated(ca).is_some())
            .map(|(_, ca)| ca.clone())
            .collect();
        let valid = cas.without(&old);
        Self {
            list,
            verifier: match unreadable {
                Some(why) => Err(why),
                None => Ok(verifier(&valid, provider)),
            },
            valid,
            outdated: old,
            denied,
        }
    }

    /// The list in `ca_file`. Without a file, `lists`, the public one first. A
    /// program with a list of its own has only the public CAs, also if the system
    /// trusts more.
    pub(super) fn all(
        ca_file: Option<&Path>,
        lists: &Lists,
        provider: &Arc<CryptoProvider>,
    ) -> Vec<Self> {
        let new = |list, cas, denied| Self::new(list, cas, denied, provider);
        if let Some(path) = ca_file {
            let cas = read_source(path)
                .map(|certs| certs.into_iter().collect())
                .with_context(|| format!("read the CA file {}", path.display()));
            return vec![new(List::File, cas, CertSet::default())];
        }
        let (system, denied) = match lists.system.read() {
            Ok(cas) => {
                // On Linux, a list that heph cannot read is empty, and not an error.
                let system = if cas.public.is_empty() {
                    Err(anyhow::anyhow!(
                        "heph found no public CAs in this system's list"
                    ))
                } else {
                    Ok(cas.added.union(&cas.public).without(&cas.denied))
                };
                (system, cas.denied)
            }
            Err(e) => (Err(e), CertSet::default()),
        };
        let public = lists.public.without(&denied);
        let denied_public = lists.public.without(&public);
        vec![
            new(List::Public, Ok(public), denied_public),
            new(List::System, system, denied),
        ]
    }

    /// Who signed the first certificate of `chain`. A CA that certainly signed it
    /// comes before one that heph cannot verify.
    fn signer(
        &self,
        chain: &[CertificateDer<'static>],
        provider: &CryptoProvider,
    ) -> Option<Signer> {
        let known = |cas| Some(signer(cas, chain, provider, false)?.0);
        let unverifiable = |cas| signer(cas, chain, provider, true)?.1;
        known(&self.valid)
            .or_else(|| known(&self.outdated))
            .map(Signer::Known)
            .or_else(|| known(&self.denied).map(Signer::Denied))
            .or_else(|| {
                let mut lists = [&self.valid, &self.outdated, &self.denied].into_iter();
                lists.find_map(unverifiable).map(Signer::Unverifiable)
            })
    }

    /// `chain` is what the server sent, its own certificate first.
    fn judge(
        &self,
        chain: &[CertificateDer<'static>],
        verifies: impl Fn(&WebPkiServerVerifier) -> Result<(), rustls::Error>,
        provider: &CryptoProvider,
    ) -> Verdict {
        let signer = self.signer(chain, provider);
        let accepts = match &self.verifier {
            Ok(Some(verifier)) => verifies(verifier),
            Ok(None) | Err(_) => Err(CertificateError::UnknownIssuer.into()),
        };
        let unreadable = self.verifier.is_err();
        let unverifiable = matches!(signer, Some(Signer::Unverifiable(_)))
            && accepts.as_ref().is_err_and(is_about_the_signer);
        let trusts = match (&accepts, &signer) {
            (Ok(()), _) => Some(true),
            (Err(_), _) if unreadable || unverifiable => None,
            (Err(e), Some(Signer::Known(_) | Signer::Unverifiable(_)))
                if refused_as_ca(e, chain) =>
            {
                None
            }
            (Err(_), _) => Some(false),
        };
        let accepts = accepts.map_err(|e| {
            let why = match &self.verifier {
                Err(unreadable) => unreadable.clone(),
                Ok(_) => why(&e, chain, signer.as_ref(), self.list),
            };
            (e, why)
        });
        let unknown_ca = signer.is_none() && !unreadable;
        let signed_by = match signer {
            Some(Signer::Known(ca)) => Some(ca),
            Some(Signer::Denied(ca)) if self.list == List::Public => Some(ca),
            _ => None,
        };
        Verdict {
            list: self.list,
            unknown_ca,
            unverifiable,
            lacks_root: self.list == List::File
                && accepts.is_ok()
                && !has_root(&self.valid, chain, provider),
            trusts,
            unreadable,
            signed_by,
            accepts,
        }
    }
}

impl Verdict {
    /// How little this says about the certificates, compared with the verdicts of
    /// other lists. The list that accepts them says most, and a public one first.
    fn rank(&self) -> u8 {
        match &self.accepts {
            Ok(()) if self.list != List::System => 0,
            Ok(()) => 1,
            Err(_) if self.signed_by.is_some() || self.unverifiable => 2,
            Err(_) => 3,
        }
    }
}

fn verifier(cas: &CertSet, provider: &Arc<CryptoProvider>) -> Option<Arc<WebPkiServerVerifier>> {
    let mut roots = RootCertStore::empty();
    // One that rustls cannot parse is missing, as for a tool.
    roots.add_parsable_certificates(cas.iter().map(|(_, ca)| ca.clone()));
    // Without a revocation list, the only error is that there are no roots.
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(provider))
        .build()
        .ok()
}

/// How today is outside the validity of `cert`, or `None`.
fn outdated(cert: &CertificateDer<'_>) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert).ok()?;
    let (now, validity) = (ASN1Time::now(), cert.validity());
    if now > validity.not_after {
        let end = validity.not_after.to_datetime().date();
        Some(format!("expired on {end}"))
    } else if now < validity.not_before {
        let start = validity.not_before.to_datetime().date();
        Some(format!("is not valid before {start}"))
    } else {
        None
    }
}

/// The CA of `cas` that signed the first certificate of `chain`, directly or
/// through others of `chain`.
///
/// With `or_unverifiable`, a CA also counts if [`is_unverifiable`]. The name of the
/// first such CA on the way is then the second value.
fn signer(
    cas: &CertSet,
    chain: &[CertificateDer<'static>],
    provider: &CryptoProvider,
    or_unverifiable: bool,
) -> Option<(CertificateDer<'static>, Option<String>)> {
    type Signed<'a> = (X509Certificate<'a>, Option<String>);
    // `None` if `ca` did not sign the certificate, else the second value.
    let signs = |ca: &X509Certificate<'_>, (cert, unverifiable): &Signed<'_>| {
        if has_signed(ca, cert, provider) {
            Some(unverifiable.clone())
        } else if or_unverifiable && is_unverifiable(ca, cert, provider) {
            let first = unverifiable.clone();
            Some(first.or_else(|| Some(name(ca.subject()))))
        } else {
            None
        }
    };
    let (own, others) = chain.split_first()?;
    let mut others: Vec<_> = others.iter().filter_map(parse).collect();
    let mut signed = VecDeque::from([(parse(own)?, None)]);
    while let Some(cert) = signed.pop_front() {
        let mut all = cas.iter().map(|(_, ca)| ca);
        let found = all.find_map(|ca| Some((ca.clone(), signs(&parse(ca)?, &cert)?)));
        if found.is_some() {
            return found;
        }
        for issuer in std::mem::take(&mut others) {
            match signs(&issuer, &cert) {
                Some(unverifiable) => signed.push_back((issuer, unverifiable)),
                None => others.push(issuer),
            }
        }
    }
    None
}

/// Whether a root CA of `cas` signed the first certificate of `chain`, directly or
/// through others of `chain` and of `cas`. A root has signed itself. A root that heph
/// cannot verify counts too: a program that wants it can use it.
fn has_root(cas: &CertSet, chain: &[CertificateDer<'static>], provider: &CryptoProvider) -> bool {
    let is_root = |ca: &CertificateDer<'_>| {
        parse(ca).is_some_and(|ca| ca.subject().as_raw() == ca.issuer().as_raw())
    };
    let cas = || cas.iter().map(|(_, ca)| ca);
    let roots: CertSet = cas().filter(|ca| is_root(ca)).cloned().collect();
    let chain: Vec<_> = chain.iter().chain(cas()).cloned().collect();
    signer(&roots, &chain, provider, true).is_some()
}

fn parse<'a>(cert: &'a CertificateDer<'_>) -> Option<X509Certificate<'a>> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert).ok()?;
    Some(cert)
}

/// Whether the key of `ca` made the signature of `cert`. The name alone does not
/// say it: a CA that was renewed can have the name of the old one and another key.
fn has_signed(
    ca: &X509Certificate<'_>,
    cert: &X509Certificate<'_>,
    provider: &CryptoProvider,
) -> bool {
    if ca.subject().as_raw() != cert.issuer().as_raw() {
        return false;
    }
    let key = &ca.public_key().subject_public_key.data;
    let (signed, signature) = (cert.tbs_certificate.as_ref(), &cert.signature_value.data);
    // An algorithm for another kind of key or signature gives an error too.
    let mut algorithms = provider.signature_verification_algorithms.all.iter();
    algorithms.any(|a| a.verify_signature(key, signed, signature).is_ok())
}

/// Whether `ca` can have signed `cert`, but `provider` has no algorithm to verify it,
/// for example because the key is on the curve P-521.
fn is_unverifiable(
    ca: &X509Certificate<'_>,
    cert: &X509Certificate<'_>,
    provider: &CryptoProvider,
) -> bool {
    let (key, signature) = (&ca.public_key().algorithm, &cert.signature_algorithm);
    let mut algorithms = provider.signature_verification_algorithms.all.iter();
    ca.subject().as_raw() == cert.issuer().as_raw()
        && are_one_family(&key.algorithm, &signature.algorithm)
        && !algorithms.any(|a| {
            is_algorithm(&a.public_key_alg_id(), key)
                && is_algorithm(&a.signature_alg_id(), signature)
        })
}

/// Whether a key of the kind `key` can make a signature of the kind `signature`. A
/// CA that was renewed can have a key of another family than the old one.
fn are_one_family(key: &Oid<'_>, signature: &Oid<'_>) -> bool {
    let rsa = oid!(1.2.840.113549.1.1);
    let ec = oid!(1.2.840.10045);
    // Ed25519 has one identifier for both.
    key == signature
        || [rsa, ec]
            .iter()
            .any(|family| key.starts_with(family) && signature.starts_with(family))
}

/// Whether `der`, the inside of an algorithm identifier, says the same as `parsed`.
fn is_algorithm(der: &[u8], parsed: &AlgorithmIdentifier<'_>) -> bool {
    let Ok((parameters, algorithm)) = Oid::from_der(der) else {
        return false;
    };
    algorithm == parsed.algorithm
        && match &parsed.parameters {
            None => parameters.is_empty(),
            Some(parsed) => Any::from_der(parameters)
                .is_ok_and(|(_, any)| any.tag() == parsed.tag() && any.data == parsed.data),
        }
}

/// Whether `e` says that no accepted CA signed the certificates. If a CA has the name
/// of the signer and another key, rustls gives the second error. It gives one of the
/// others if it has no algorithm for that key and this signature.
fn is_about_the_signer(e: &rustls::Error) -> bool {
    use CertificateError as E;
    matches!(
        e,
        rustls::Error::InvalidCertificate(
            E::UnknownIssuer
                | E::BadSignature
                | E::UnsupportedSignatureAlgorithmContext { .. }
                | E::UnsupportedSignatureAlgorithmForPublicKeyContext { .. }
        )
    )
}

/// Whether `e` says only that the server's own certificate is a CA. rustls refuses
/// each such certificate. Other TLS libraries accept one that they trust.
fn refused_as_ca(e: &rustls::Error, chain: &[CertificateDer<'_>]) -> bool {
    // rustls has no variant for it. It looks at the dates first, and at the rest
    // of the certificate later.
    matches!(
        e,
        rustls::Error::InvalidCertificate(CertificateError::Other(_))
    ) && chain.first().is_some_and(is_ca)
}

/// Why the certificates `chain` do not verify, for a person.
fn why(
    e: &rustls::Error,
    chain: &[CertificateDer<'_>],
    signer: Option<&Signer>,
    list: List,
) -> String {
    use CertificateError as E;

    let named = |cert| names(cert).map_or_else(String::new, |(name, _)| format!(" {name:?}"));
    let is_ca = refused_as_ca(e, chain);
    if is_ca || is_about_the_signer(e) {
        return match signer {
            Some(Signer::Denied(ca)) => {
                format!("this system refuses the CA{} that signed it", named(ca))
            }
            Some(_) if is_ca => "the server's own certificate is a CA, and heph cannot verify \
                                 such a certificate. Some programs accept it"
                .to_string(),
            Some(Signer::Unverifiable(ca)) => format!(
                "heph cannot verify the kind of key or signature of the CA {ca:?}, so it does \
                 not know whether a CA in {list} signed it. A program may accept it"
            ),
            Some(Signer::Known(ca)) if let Some(when) = outdated(ca) => {
                format!("the CA{} that signed it {when}", named(ca))
            }
            _ => format!("no CA in {list} signed it"),
        };
    }
    let rustls::Error::InvalidCertificate(e) = e else {
        return printable(&e.to_string());
    };
    match e {
        E::Expired | E::ExpiredContext { .. } | E::NotValidYet | E::NotValidYetContext { .. } => {
            let mut dated = chain.iter().filter_map(|c| Some((c, outdated(c)?)));
            dated.next().map_or_else(
                || "a certificate that the server sent is outside its validity".to_string(),
                |(cert, when)| format!("the certificate{} {when}", named(cert)),
            )
        }
        E::NotValidForName | E::NotValidForNameContext { .. } => {
            "it is for another host".to_string()
        }
        E::InvalidPurpose | E::InvalidPurposeContext { .. } => {
            "it is not a certificate for a server".to_string()
        }
        e => format!(
            "it breaks a rule for certificates: {}",
            printable(&e.to_string())
        ),
    }
}

/// Keeps what the server presents, also when it does not verify, and then says
/// so to rustls, which ends the connection.
#[derive(Debug)]
pub(super) struct Recorder {
    pub(super) trusts: Vec<Trust>,
    /// See [`Lists::own`].
    pub(super) own: Option<Arc<dyn ServerCertVerifier>>,
    pub(super) provider: Arc<CryptoProvider>,
    pub(super) seen: Mutex<Option<Seen>>,
}

#[derive(Debug)]
pub(super) struct Seen {
    pub(super) chain: Vec<CertificateDer<'static>>,
    /// Of the list that says most about the certificates.
    pub(super) verdict: Verdict,
    /// [`Verdict::trusts`] of [`List::System`], if that is one of the lists.
    pub(super) system_trusts: Option<bool>,
}

impl ServerCertVerifier for Recorder {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verifies = |by: &WebPkiServerVerifier| {
            by.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
                .map(drop)
        };
        let chain: Vec<_> = std::iter::once(end_entity)
            .chain(intermediates)
            .map(|c| c.clone().into_owned())
            .collect();
        let trusts = self.trusts.iter();
        let verdicts: Vec<_> = trusts
            .map(|trust| trust.judge(&chain, verifies, &self.provider))
            .collect();
        let system = verdicts.iter().find(|v| v.list == List::System);
        let mut system_trusts = system.and_then(|v| v.trusts);
        // Of two that say as much, the last counts: the system has more CAs.
        let verdict = verdicts.into_iter().rev().min_by_key(Verdict::rank);
        let mut verdict =
            verdict.ok_or_else(|| rustls::Error::General("there is no list of CAs".to_string()))?;
        if let Some(own) = &self.own {
            let answer =
                own.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
            verdict.accepts = answer.map(drop).map_err(|e| {
                // A list that accepts the certificate, or that heph cannot read, does
                // not explain the refusal.
                let why = match verdict.accepts {
                    Err((_, why)) if !verdict.unreadable => why,
                    _ => e.to_string(),
                };
                (e, why)
            });
            verdict.lacks_root = false;
            system_trusts = None;
        }
        let answer = verdict.accepts.clone().map_err(|(e, _)| e);
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(Seen {
            chain,
            verdict,
            system_trusts,
        });
        answer.map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
