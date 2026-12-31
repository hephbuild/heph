//! What tools and distributions do about CAs, as data: the one place that names
//! any of them. The engine reads these and knows no tool.
//!
//! A variable that only a plugin's tools read does not belong here. It needs no
//! entry either: one that reaches a target as heph itself has it is recognized
//! by its value (see [`super::settings::Machine::apply`]).

/// A variable that names a CA file for some tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaVar {
    pub name: &'static str,
    pub kind: CaVarKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaVarKind {
    /// The file takes the place of the list of most tools: a target that
    /// declares it chose its list.
    Main,
    /// The file takes the place of one tool's list.
    Replaces,
    /// The file adds to a tool's list.
    Adds,
}

const fn var(name: &'static str, kind: CaVarKind) -> CaVar {
    CaVar { name, kind }
}

/// Every CA variable that heph sets, and whose file it merges.
pub const CA_VARS: [CaVar; 7] = [
    var("SSL_CERT_FILE", CaVarKind::Main),
    var("REQUESTS_CA_BUNDLE", CaVarKind::Replaces),
    var("CURL_CA_BUNDLE", CaVarKind::Replaces),
    var("GIT_SSL_CAINFO", CaVarKind::Replaces),
    var("NODE_EXTRA_CA_CERTS", CaVarKind::Adds),
    var("AWS_CA_BUNDLE", CaVarKind::Replaces),
    var("CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE", CaVarKind::Replaces),
];

/// The variables that hold a proxy, in upper or lower case.
pub(super) const PROXY_VARS: [&str; 3] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];

/// The systems' own bundles, from the root folder. A variable that names one of
/// them, with links followed, adds nothing.
pub(super) const PUBLIC_FILES: [&str; 5] = [
    "etc/ssl/cert.pem",
    // SUSE
    "etc/ssl/ca-bundle.pem",
    "etc/ssl/certs/ca-certificates.crt",
    "etc/ssl/certs/ca-bundle.crt",
    "etc/pki/tls/certs/ca-bundle.crt",
];

/// Where a Linux distribution keeps the CAs that an admin adds.
#[cfg(any(test, not(target_os = "macos")))]
pub(super) struct AddedDir {
    /// From the root folder.
    pub(super) dir: &'static str,
    /// Only files with this extension, in every folder below. Else each file in
    /// the folder itself.
    pub(super) only: Option<&'static str>,
}

#[cfg(any(test, not(target_os = "macos")))]
pub(super) const ADDED_DIRS: [AddedDir; 4] = [
    // Debian: what `update-ca-certificates` reads.
    AddedDir {
        dir: "usr/local/share/ca-certificates",
        only: Some("crt"),
    },
    // Fedora
    AddedDir {
        dir: "etc/pki/ca-trust/source/anchors",
        only: None,
    },
    // Arch
    AddedDir {
        dir: "etc/ca-certificates/trust-source/anchors",
        only: None,
    },
    // SUSE
    AddedDir {
        dir: "etc/pki/trust/anchors",
        only: None,
    },
];

/// The bundles that distributions generate, from the root folder, of which the
/// first that is there counts.
#[cfg(any(test, not(target_os = "macos")))]
pub(super) const SYSTEM_BUNDLES: [&str; 5] = [
    "etc/ssl/certs/ca-certificates.crt",
    "etc/pki/tls/certs/ca-bundle.crt",
    "etc/ssl/certs/ca-bundle.crt",
    // SUSE
    "etc/ssl/ca-bundle.pem",
    "etc/ssl/cert.pem",
];
