//! The caches trust a CA that only a variable names. This file has one test, because
//! it changes the environment of its process.
//!
//! On Linux, rustls itself reads `SSL_CERT_FILE` too. So only macOS shows that the
//! clients have heph's roots.

use cache_objstore::object_store::ClientOptions;
use cache_objstore::object_store::client::{HttpConnector, HttpRequestBody};
use cache_objstore::{NegotiatingConnector, StatusConnector, ensure_rustls_provider_installed};
use tls_testkit::Interceptor;

#[test]
fn a_cache_trusts_a_ca_that_only_a_variable_names() {
    let server = Interceptor::start_http("cached").expect("start");
    let dir = tempfile::tempdir().expect("tempdir");
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, server.ca_pem()).expect("write");
    // SAFETY: no other thread of this process reads or changes the environment: this
    // is its only test, and the server's thread does neither.
    unsafe { std::env::set_var("SSL_CERT_FILE", &ca) };
    // SAFETY: as above.
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    ensure_rustls_provider_installed();

    let connectors: [(&str, &dyn HttpConnector); 2] = [
        ("object_store's own client", &<StatusConnector>::default()),
        ("heph's client", &NegotiatingConnector::new("test")),
    ];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    for (i, (name, connector)) in connectors.into_iter().enumerate() {
        let client = connector.connect(&ClientOptions::default()).expect(name);
        let request = hyper::Request::get(format!("https://{}/blob", server.addr()))
            .body(HttpRequestBody::empty())
            .expect("request");
        let answer = runtime.block_on(client.execute(request)).expect(name);
        assert!(answer.status().is_success(), "{name}: {}", answer.status());
        assert_eq!(server.trusted() as usize, i + 1, "{name}");
    }
}
