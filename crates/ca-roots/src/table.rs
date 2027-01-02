//! What systems and distributions do about CAs, as data. This is the only place
//! that names any of them.
//!
//! A variable that only some tools read does not belong here. The workspace's
//! config names it (`CaVars` in the `execrunner` crate).

/// The one CA variable that heph sets without any config. Its file replaces the CA
/// list of most programs, so a target that declares it has chosen its list.
///
/// heph reads it in its own environment too ([`crate::own_file`]).
pub const MAIN_CA_VAR: &str = "SSL_CERT_FILE";

/// The variables that hold a proxy, in upper or lower case.
pub const PROXY_VARS: [&str; 3] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];

/// Where a Linux distribution keeps the CAs that an admin adds.
#[cfg(any(test, not(target_os = "macos")))]
pub(super) struct AddedDir {
    /// From the root folder.
    pub(super) dir: &'static str,
    /// With `Some`, heph reads only files with this extension, also in the folders
    /// below. With `None`, it reads each file in the folder itself.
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

/// The systems' own bundles, from the root folder. On Linux heph reads the first one
/// that exists. A variable that names one of them, with links followed, adds nothing.
pub const SYSTEM_BUNDLES: [&str; 5] = [
    "etc/ssl/certs/ca-certificates.crt",
    "etc/pki/tls/certs/ca-bundle.crt",
    "etc/ssl/certs/ca-bundle.crt",
    // SUSE
    "etc/ssl/ca-bundle.pem",
    "etc/ssl/cert.pem",
];
