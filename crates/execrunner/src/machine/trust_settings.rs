//! Which certificates the trust settings of macOS trust for TLS to every host.
//!
//! Each domain has a list of entries for a certificate, and an entry can apply to
//! one use or one host only. A bundle has no such limits: a tool trusts each CA in
//! it for every host. So a CA that is trusted only for mail, or only for one host,
//! must stay out.

use super::certs::CertSet;
use super::store::{OsCas, Place};
use rustls_pki_types::CertificateDer;

const USERS_SETTINGS: &str = "the user's trust settings in the macOS Keychain";
const ADMINS_SETTINGS: &str = "the admin's trust settings in the macOS Keychain";

/// Whose settings they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Domain {
    User,
    Admin,
    /// The settings that macOS ships.
    System,
}

/// What an entry says about its certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Trust,
    Deny,
    /// The entry applies, but gives no trust. macOS then reads no later entry.
    Open,
}

/// One entry of the settings that a domain has for a certificate.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Whether it applies to the certificates of TLS servers.
    tls: bool,
    /// Whether it applies to less than every use of that kind, such as to one
    /// host or one app.
    limited: bool,
    answer: Answer,
}

/// The entries of one certificate, for each domain that has settings for it. A
/// domain with an empty list trusts the certificate for everything.
type Settings = Vec<(Domain, Vec<Entry>)>;

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Added,
    Public,
    Denied,
}

/// What `settings` say about TLS. `None` if they do not decide.
fn decide(settings: &[(Domain, Vec<Entry>)]) -> Option<Verdict> {
    // This also counts a deny for one host. A bundle cannot hold a CA for all
    // hosts but one.
    let denies = |e: &Entry| e.tls && e.answer == Answer::Deny;
    if settings
        .iter()
        .any(|(_, entries)| entries.iter().any(denies))
    {
        return Some(Verdict::Denied);
    }
    let of = |domain| settings.iter().find(|(d, _)| *d == domain);
    let trusts = |(_, entries): &(Domain, Vec<Entry>)| {
        // The first entry that applies decides, as in macOS.
        let first = entries.iter().find(|e| e.tls && !e.limited);
        entries.is_empty() || first.is_some_and(|e| e.answer == Answer::Trust)
    };
    // In macOS, the settings of an admin replace those of the user.
    if of(Domain::Admin)
        .or_else(|| of(Domain::User))
        .is_some_and(trusts)
    {
        return Some(Verdict::Added);
    }
    of(Domain::System)
        .is_some_and(trusts)
        .then_some(Verdict::Public)
}

/// Sort the certificates by what their settings say.
fn sort(certs: impl IntoIterator<Item = (CertificateDer<'static>, Settings)>) -> OsCas {
    let (mut user, mut admin) = (Vec::new(), Vec::new());
    let (mut public, mut denied) = (Vec::new(), Vec::new());
    for (cert, settings) in certs {
        match decide(&settings) {
            // The settings of an admin decide, if there are any.
            Some(Verdict::Added) if settings.iter().any(|(d, _)| *d == Domain::Admin) => {
                admin.push(cert);
            }
            Some(Verdict::Added) => user.push(cert),
            Some(Verdict::Public) => public.push(cert),
            Some(Verdict::Denied) => denied.push(cert),
            None => {}
        }
    }
    let looked_in = [(USERS_SETTINGS, user), (ADMINS_SETTINGS, admin)];
    let looked_in = looked_in.map(|(name, added)| Place {
        name: name.to_string(),
        added: added.into_iter().collect(),
    });
    OsCas {
        added: looked_in
            .iter()
            .fold(CertSet::default(), |all, place| all.union(&place.added)),
        public: public.into_iter().collect(),
        denied: denied.into_iter().collect(),
        looked_in: looked_in.into(),
    }
}

#[cfg(target_os = "macos")]
pub(super) use keychain::read;

#[cfg(target_os = "macos")]
mod keychain {
    use super::{Answer, Domain, Entry, OsCas, Settings, sort};
    use anyhow::Context as _;
    use core_foundation::ConcreteCFType;
    use core_foundation::array::{CFArray, CFArrayRef};
    use core_foundation::base::{CFType, TCFType as _};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::{CFString, CFStringRef};
    use rustls_pki_types::CertificateDer;
    use security_framework::certificate::SecCertificate;
    use security_framework::policy::SecPolicy;
    use security_framework::trust_settings::{Domain as OsDomain, TrustSettings};
    use security_framework_sys::base::{SecPolicyRef, errSecSuccess};
    use security_framework_sys::certificate::kSecPolicyAppleSSL;
    use security_framework_sys::trust_settings::{
        SecTrustSettingsCopyTrustSettings, kSecTrustSettingsResultDeny,
        kSecTrustSettingsResultTrustAsRoot, kSecTrustSettingsResultTrustRoot,
    };
    use std::collections::HashMap;

    // `security-framework-sys` does not have these.
    unsafe extern "C" {
        fn SecPolicyCopyProperties(policy: SecPolicyRef) -> CFDictionaryRef;
        static kSecPolicyOid: CFStringRef;
        static kSecPolicyClient: CFStringRef;
    }

    // The keys of an entry, from `SecTrustSettings.h`.
    const POLICY: &str = "kSecTrustSettingsPolicy";
    const POLICY_NAME: &str = "kSecTrustSettingsPolicyName";
    const POLICY_STRING: &str = "kSecTrustSettingsPolicyString";
    const APPLICATION: &str = "kSecTrustSettingsApplication";
    const KEY_USAGE: &str = "kSecTrustSettingsKeyUsage";
    const RESULT: &str = "kSecTrustSettingsResult";
    /// The bit of [`KEY_USAGE`] for a key that signs certificates.
    const SIGNS_CERTIFICATES: i64 = 8;

    /// The certificates that the trust settings name. A certificate that is only
    /// in a keychain does not count, because an interceptor's intermediates are
    /// there too.
    pub(in crate::machine) fn read() -> anyhow::Result<OsCas> {
        let mut found: HashMap<CertificateDer<'static>, Settings> = HashMap::new();
        for (domain, os) in [
            (Domain::User, OsDomain::User),
            (Domain::Admin, OsDomain::Admin),
            (Domain::System, OsDomain::System),
        ] {
            let certs = TrustSettings::new(os)
                .iter()
                .with_context(|| format!("read the {domain:?} trust settings"))?;
            for cert in certs {
                let entries =
                    entries(&cert, os).with_context(|| format!("read a {domain:?} setting"))?;
                let der = CertificateDer::from(cert.to_der());
                found.entry(der).or_default().push((domain, entries));
            }
        }
        Ok(sort(found))
    }

    /// The raw entries. `TrustSettings::tls_trust_settings_for_certificate` returns
    /// one answer for all of them, and gives the same one for a certificate that is
    /// trusted for everything and one that is trusted only for mail.
    fn entries(cert: &SecCertificate, domain: OsDomain) -> anyhow::Result<Vec<Entry>> {
        let mut list: CFArrayRef = std::ptr::null();
        // SAFETY: `cert` is a live certificate, and `list` can hold the result.
        let status = unsafe {
            SecTrustSettingsCopyTrustSettings(cert.as_concrete_TypeRef(), domain.into(), &mut list)
        };
        anyhow::ensure!(
            status == errSecSuccess && !list.is_null(),
            "macOS returned the error {status}"
        );
        // SAFETY: after a success this is an array of dictionaries, which the
        // caller releases.
        let list = unsafe { CFArray::<CFDictionary>::wrap_under_create_rule(list) };
        Ok(list.iter().map(|fields| entry(&fields)).collect())
    }

    fn entry(fields: &CFDictionary) -> Entry {
        let field = |name: &'static str| get(fields, &CFString::from_static_string(name));
        let number = |name| Some(as_a::<CFNumber>(&field(name)?).and_then(|n| n.to_i64()));
        let is = |value: i64, result: u32| value == i64::from(result);
        // The policy that macOS returns does not say whether it is for clients or
        // servers. Only its name does. An entry can also have a name and no policy,
        // if macOS does not know the policy.
        let named_for_servers = field(POLICY_NAME)
            .is_none_or(|n| as_a::<CFString>(&n).is_some_and(|n| n == "sslServer"));
        Entry {
            tls: named_for_servers
                && field(POLICY)
                    .is_none_or(|p| as_a::<SecPolicy>(&p).is_some_and(|p| is_for_servers(&p))),
            limited: field(POLICY_STRING).is_some()
                || field(APPLICATION).is_some()
                || number(KEY_USAGE)
                    .is_some_and(|u| u.is_none_or(|bits| bits & SIGNS_CERTIFICATES == 0)),
            answer: match number(RESULT) {
                // macOS documents that no result means trust.
                None => Answer::Trust,
                Some(Some(r))
                    if is(r, kSecTrustSettingsResultTrustRoot)
                        || is(r, kSecTrustSettingsResultTrustAsRoot) =>
                {
                    Answer::Trust
                }
                Some(Some(r)) if is(r, kSecTrustSettingsResultDeny) => Answer::Deny,
                Some(_) => Answer::Open,
            },
        }
    }

    /// Whether `policy` is the one that checks the certificate of a TLS server.
    fn is_for_servers(policy: &SecPolicy) -> bool {
        // SAFETY: `policy` is a live policy.
        let fields = unsafe { SecPolicyCopyProperties(policy.as_concrete_TypeRef()) };
        if fields.is_null() {
            return false;
        }
        // SAFETY: this is a dictionary, which the caller releases.
        let fields: CFDictionary = unsafe { CFDictionary::wrap_under_create_rule(fields) };
        // SAFETY: the Security framework sets this string and never changes it.
        let oid = unsafe { kSecPolicyOid };
        // SAFETY: as above.
        let client = unsafe { kSecPolicyClient };
        // SAFETY: as above.
        let tls = unsafe { kSecPolicyAppleSSL };
        // SAFETY: each of the three is a live string.
        let string = |s: CFStringRef| unsafe { CFString::wrap_under_get_rule(s) };
        let is_tls =
            get(&fields, &string(oid)).and_then(|v| as_a::<CFString>(&v)) == Some(string(tls));
        let for_clients = get(&fields, &string(client))
            .and_then(|v| as_a::<CFBoolean>(&v))
            .is_some_and(bool::from);
        is_tls && !for_clients
    }

    fn get(fields: &CFDictionary, name: &CFString) -> Option<CFType> {
        let value = fields.find(name.as_CFTypeRef())?;
        // SAFETY: the dictionary holds Core Foundation objects, and this one gets
        // its own reference.
        Some(unsafe { CFType::wrap_under_get_rule(*value) })
    }

    fn as_a<T: ConcreteCFType>(value: &CFType) -> Option<T> {
        value.downcast::<T>()
    }

    #[cfg(test)]
    mod tests {
        use super::super::{Verdict, decide};
        use super::*;
        use security_framework::secure_transport::SslProtocolSide;

        fn verdict(entries: &[&[(&'static str, CFType)]]) -> Option<Verdict> {
            let entries = entries.iter().map(|fields| {
                let fields = fields.iter().map(|(name, value)| {
                    let name = CFString::from_static_string(name);
                    (name.as_CFType(), value.clone())
                });
                let fields: Vec<_> = fields.collect();
                entry(&CFDictionary::from_CFType_pairs(&fields).into_untyped())
            });
            decide(&[(Domain::Admin, entries.collect())])
        }

        /// These are entries as macOS returns them. Nothing here reads or changes
        /// the settings of this machine.
        #[test]
        fn an_entry_of_macos_is_read_with_its_limits() {
            let tls = || SecPolicy::create_ssl(SslProtocolSide::SERVER, None).as_CFType();
            let clients = SecPolicy::create_ssl(SslProtocolSide::CLIENT, None).as_CFType();
            let other = SecPolicy::create_x509().as_CFType();
            let host = CFString::from_static_string("one.example.com").as_CFType();
            let number = |n: i32| CFNumber::from(n).as_CFType();
            let (added, denied) = (Some(Verdict::Added), Some(Verdict::Denied));

            assert_eq!(verdict(&[]), added);
            assert_eq!(verdict(&[&[]]), added);
            assert_eq!(verdict(&[&[(POLICY, tls())]]), added);
            assert_eq!(verdict(&[&[(POLICY, tls()), (RESULT, number(1))]]), added);
            assert_eq!(verdict(&[&[(RESULT, number(2))]]), added);
            assert_eq!(verdict(&[&[(KEY_USAGE, number(-1))]]), added);
            assert_eq!(verdict(&[&[(POLICY, tls()), (RESULT, number(3))]]), denied);

            let name = |n| (POLICY_NAME, CFString::from_static_string(n).as_CFType());
            assert_eq!(verdict(&[&[(POLICY, tls()), name("sslServer")]]), added);
            assert_eq!(verdict(&[&[(POLICY, tls()), name("sslClient")]]), None);
            assert_eq!(verdict(&[&[name("SMIME")]]), None);

            assert_eq!(verdict(&[&[(POLICY, clients)]]), None);
            assert_eq!(verdict(&[&[(POLICY, other)]]), None);
            assert_eq!(verdict(&[&[(POLICY, host.clone())]]), None);
            assert_eq!(
                verdict(&[&[(POLICY, tls()), (POLICY_STRING, host.clone())]]),
                None
            );
            assert_eq!(verdict(&[&[(APPLICATION, host.clone())]]), None);
            assert_eq!(verdict(&[&[(KEY_USAGE, number(1))]]), None);
            assert_eq!(verdict(&[&[(RESULT, number(4))]]), None);
            assert_eq!(verdict(&[&[(RESULT, host)]]), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::certs::tests::der;

    const fn entry(tls: bool, limited: bool, answer: Answer) -> Entry {
        Entry {
            tls,
            limited,
            answer,
        }
    }

    const TLS: Entry = entry(true, false, Answer::Trust);
    const MAIL_ONLY: Entry = entry(false, false, Answer::Trust);
    const ONE_HOST: Entry = entry(true, true, Answer::Trust);
    const OPEN: Entry = entry(true, false, Answer::Open);
    const DENY: Entry = entry(true, false, Answer::Deny);
    const DENY_ONE_HOST: Entry = entry(true, true, Answer::Deny);
    const DENY_MAIL: Entry = entry(false, false, Answer::Deny);

    /// Without these rules, a CA that a user trusts for one host could sign for
    /// every host.
    #[test]
    fn only_a_ca_that_is_trusted_for_every_host_is_added() {
        for (entries, verdict) in [
            (vec![], Some(Verdict::Added)),
            (vec![TLS], Some(Verdict::Added)),
            (vec![MAIL_ONLY, ONE_HOST, TLS], Some(Verdict::Added)),
            (vec![DENY_MAIL, TLS], Some(Verdict::Added)),
            (vec![MAIL_ONLY], None),
            (vec![ONE_HOST], None),
            (vec![MAIL_ONLY, ONE_HOST], None),
            (vec![OPEN], None),
            (vec![OPEN, TLS], None),
            (vec![TLS, OPEN], Some(Verdict::Added)),
            (vec![DENY], Some(Verdict::Denied)),
            (vec![TLS, DENY], Some(Verdict::Denied)),
            (vec![TLS, DENY_ONE_HOST], Some(Verdict::Denied)),
        ] {
            for domain in [Domain::User, Domain::Admin] {
                let settings = [(domain, entries.clone())];
                assert_eq!(decide(&settings), verdict, "{settings:?}");
            }
        }
    }

    #[test]
    fn an_admins_settings_replace_a_users_and_a_deny_always_wins() {
        use Domain::{Admin, System, User};
        for (settings, verdict) in [
            (vec![], None),
            (vec![(System, vec![])], Some(Verdict::Public)),
            (vec![(System, vec![MAIL_ONLY])], None),
            (vec![(User, vec![TLS]), (Admin, vec![MAIL_ONLY])], None),
            (
                vec![(User, vec![MAIL_ONLY]), (Admin, vec![TLS])],
                Some(Verdict::Added),
            ),
            (
                vec![(User, vec![ONE_HOST]), (System, vec![])],
                Some(Verdict::Public),
            ),
            (
                vec![(User, vec![MAIL_ONLY]), (Admin, vec![DENY])],
                Some(Verdict::Denied),
            ),
            (
                vec![(User, vec![TLS]), (Admin, vec![DENY])],
                Some(Verdict::Denied),
            ),
            (
                vec![(User, vec![DENY]), (Admin, vec![TLS]), (System, vec![])],
                Some(Verdict::Denied),
            ),
        ] {
            assert_eq!(decide(&settings), verdict, "{settings:?}");
        }
    }

    #[test]
    fn a_users_and_an_admins_cas_are_added_and_those_of_macos_public() {
        let set = |certs: &[u8]| -> CertSet { certs.iter().map(|n| der(*n)).collect() };
        let got = sort([
            (der(1), vec![(Domain::User, vec![])]),
            (der(2), vec![(Domain::Admin, vec![TLS])]),
            (der(3), vec![(Domain::System, vec![])]),
            (der(4), vec![(Domain::Admin, vec![DENY])]),
            (der(5), vec![(Domain::User, vec![MAIL_ONLY])]),
            (
                der(6),
                vec![(Domain::User, vec![TLS]), (Domain::Admin, vec![TLS])],
            ),
        ]);
        assert_eq!(got.added, set(&[1, 2, 6]));
        let place = |name: &str, certs| Place {
            name: name.to_string(),
            added: set(certs),
        };
        assert_eq!(
            got.looked_in,
            [place(USERS_SETTINGS, &[1]), place(ADMINS_SETTINGS, &[2, 6])]
        );
        assert_eq!(got.public, set(&[3]));
        assert_eq!(got.denied, set(&[4]));
    }
}
