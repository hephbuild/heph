//! On Linux, `SSL_CERT_FILE` replaces the store of the system for rustls, so heph adds
//! the system's roots back. Without that, a download from a public server fails when
//! the variable names only a company's CA.
//!
//! This file has one test, because it changes the environment of its process.
#![cfg(all(feature = "client", target_os = "linux"))]

use ca_roots::certs::{parse, read_source};
use ca_roots::table::SYSTEM_BUNDLES;
use std::path::Path;

#[test]
fn a_system_root_stays_trusted_while_ssl_cert_file_names_another_file() {
    let bundle = SYSTEM_BUNDLES.iter().map(|b| Path::new("/").join(b));
    let bundle = bundle.into_iter().find(|b| b.is_file());
    let of_system = read_source(&bundle.expect("this system has a bundle")).expect("its roots");

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("ca.pem");
    let ca = tls_testkit::rsa_ca_pem("a company").expect("make a CA");
    std::fs::write(&file, &ca).expect("write");
    // SAFETY: this is the only test of the process, and no other thread of it reads or
    // changes the environment.
    unsafe { std::env::set_var("SSL_CERT_FILE", &file) };

    let roots = ca_roots::client::roots();
    let added = &parse(ca.as_bytes()).expect("a certificate")[0];
    assert!(roots.contains(added), "the CA that the variable names");
    // rustls can refuse a few old roots, and heph leaves those out.
    let kept = of_system.iter().filter(|cert| roots.contains(cert)).count();
    assert!(
        kept * 10 >= of_system.len() * 9 && kept > 0,
        "{kept} of the {} roots of the system",
        of_system.len()
    );
    assert_eq!(ca_roots::client::certificates().count(), roots.len());
}
