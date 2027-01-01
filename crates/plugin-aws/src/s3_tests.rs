use super::*;
use hplugin::credential::Material;
use hplugin::credential::kit::testing::{
    PresenterNow, assert_helper_fields_decode, check, material, present_req,
};
use hplugin::credential::kit::{HttpHelperAnswer, HttpHelperHeaders, parse_http_helper_answer};
use serde_json::json;
use std::collections::BTreeMap;

/// The example keys of AWS's documentation.
const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
const TOKEN: &str = "SECRET/session+token==";

pub(crate) fn keys() -> Material {
    material(
        &[("access_key_id", KEY_ID), ("secret_access_key", SECRET)],
        None,
    )
}

fn temporary_keys(token: &str) -> Material {
    material(
        &[
            ("access_key_id", KEY_ID),
            ("secret_access_key", SECRET),
            ("session_token", token),
        ],
        None,
    )
}

/// The presenter's answer to a request for `uri`. `config` holds the
/// credential's settings.
fn answer(config: serde_json::Value, uri: &str, m: Material) -> anyhow::Result<HttpHelperAnswer> {
    let req = RespondRequest {
        operation: None,
        stdin: HttpHelperRequest::new(uri).encode()?,
        material: m,
        config: Some(config),
    };
    parse_http_helper_answer(&PresenterNow::respond(&S3Auth, &req)?)
}

/// The headers that sign a request for `uri`. A refusal is an error with its
/// reason.
fn ask(config: serde_json::Value, uri: &str, m: Material) -> anyhow::Result<HttpHelperHeaders> {
    match answer(config, uri, m)? {
        HttpHelperAnswer::Headers(headers) => Ok(headers),
        HttpHelperAnswer::Refused(reason) => anyhow::bail!(reason),
    }
}

/// Why the presenter refuses `uri`. Checks that the reason quotes no secret.
fn refusal(config: serde_json::Value, uri: &str) -> String {
    refusal_with(config, uri, keys())
}

/// [`refusal`] of a credential whose source yields `m`.
fn refusal_with(config: serde_json::Value, uri: &str, m: Material) -> String {
    match answer(config, uri, m) {
        Ok(HttpHelperAnswer::Refused(reason)) => {
            assert!(
                !reason.contains(SECRET) && !reason.contains("SECRET"),
                "{reason}"
            );
            reason
        }
        Ok(HttpHelperAnswer::Headers(_)) => panic!("{uri} is signed"),
        Err(e) => panic!("{uri} is an error and not a refusal: {e:#}"),
    }
}

fn region_of(answer: &HttpHelperHeaders) -> String {
    let auth = &answer["authorization"][0];
    auth.split('/').nth(2).expect("a scope").to_string()
}

fn signed_region(config: serde_json::Value, uri: &str) -> Result<String, String> {
    ask(config, uri, keys())
        .map(|a| region_of(&a))
        .map_err(|e| format!("{e:#}"))
}

#[path = "s3_verifier.rs"]
mod verifier;

/// The examples are in the S3 API reference, under "Examples: Signature
/// Calculations in AWS Signature Version 4".
#[test]
fn the_verifier_agrees_with_the_examples_aws_publishes() {
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    // The SHA-256 of "Welcome to Amazon S3."
    let welcome = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
    for (method, target, body, more, want) in [
        (
            "GET",
            "/test.txt",
            empty,
            vec![("range", "bytes=0-9")],
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
        ),
        // The signature covers the encoded key, even if the request does not
        // encode it.
        (
            "PUT",
            "/test$file.text",
            welcome,
            vec![
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
        ),
        (
            "GET",
            "/?lifecycle",
            empty,
            vec![],
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
        ),
        (
            "GET",
            "/?max-keys=2&prefix=J",
            empty,
            vec![],
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
        ),
    ] {
        let headers: BTreeMap<String, String> = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", body),
            ("x-amz-date", "20130524T000000Z"),
        ]
        .into_iter()
        .chain(more)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            verifier::signature(method, target, &headers, SECRET, "us-east-1"),
            want,
            "{method} {target}"
        );
    }
}

/// Checks `answer` as S3 does, against the request line and the `Host` that a
/// client sends for `uri`. The signature must cover every header of the answer.
pub(crate) fn assert_verifies(uri: &str, answer: &HttpHelperHeaders, region: &str) {
    // `Url` drops the default port, as a client does in `Host`.
    let sent = Url::parse(uri).expect("url");
    let after_scheme = sent.as_str().split_once("://").expect("scheme").1;
    let (host, target) = after_scheme.split_once('/').expect("path");
    let mut head = format!("GET /{target} HTTP/1.1\r\nhost: {host}\r\n");
    for (name, values) in answer {
        assert!(
            name == "authorization" || name.starts_with("x-amz-"),
            "the signature does not cover `{name}`"
        );
        head.push_str(&format!("{name}: {}\r\n", values.join(",")));
    }
    assert_eq!(
        verifier::verify(&head, KEY_ID, SECRET, region),
        Ok(()),
        "{uri}"
    );
}

/// The signature is for the URL as the client sends it. If S3 would sign the
/// path in another way, the error names the character and its right form.
#[test]
fn s3_signs_the_url_as_sent() {
    let base = "https://acme.s3.eu-west-1.amazonaws.com";
    for target in [
        "/models/v7/model.bin",
        "/",
        "",
        "/a%20b",
        "/%2B%25%3D%26%3F%23",
        "/%C3%A9",
        // A URL parser encodes these two as S3 does.
        "/a b",
        "/é",
        "/a//b/",
        "//a",
        "/~a-b_c.d",
        // A key that is not UTF-8 can be signed.
        "/%FF",
        "/k?versionId=abc.D_e-F~1",
        "/k?versionId=a%2Bb%2Fc%3D",
        "/k?versionId=a/b:c",
        "/k?z=1&versionId=v&a=2",
        "/k?acl",
        // A client sends no fragment and no `..`, so the signature leaves them
        // out.
        "/k#fragment",
        "/a/../b",
    ] {
        let uri = format!("{base}{target}");
        let wire = uri.split('#').next().expect("a url");
        let answer = ask(json!({}), &uri, keys()).unwrap_or_else(|e| panic!("{uri}: {e:#}"));
        assert_verifies(wire, &answer, "eu-west-1");
        let names: Vec<&str> = answer.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["authorization", "x-amz-content-sha256", "x-amz-date"]
        );
        assert_eq!(answer["x-amz-content-sha256"], ["UNSIGNED-PAYLOAD"]);

        let answer = ask(json!({}), &uri, temporary_keys(TOKEN)).expect("temporary keys");
        assert_eq!(answer["x-amz-security-token"], [TOKEN]);
        assert_verifies(wire, &answer, "eu-west-1");
    }
    // `Host` is signed as it is sent. It holds the port, except the default one.
    let endpoint = json!({"endpoint": "https://objects.acme.dev:8443"});
    let uri = "https://objects.acme.dev:8443/b/k";
    let answer = ask(endpoint, uri, keys()).expect("a port");
    assert_verifies(uri, &answer, "us-east-1");
    let uri = "https://acme.s3.eu-west-1.amazonaws.com:443/k";
    let answer = ask(json!({}), uri, keys()).expect("the default port");
    assert_verifies(uri, &answer, "eu-west-1");

    // An empty session token counts as no token.
    let answer = ask(json!({}), base, temporary_keys("")).expect("no token");
    assert!(!answer.contains_key("x-amz-security-token"), "{answer:?}");

    for (path, has, signs) in [
        ("/a+b", "+", "%2B"),
        ("/a=b", "=", "%3D"),
        ("/a&b", "&", "%26"),
        ("/a@b", "@", "%40"),
        ("/a:b", ":", "%3A"),
        ("/a,b", ",", "%2C"),
        ("/a(b", "(", "%28"),
        ("/a!b", "!", "%21"),
        ("/a*b", "*", "%2A"),
        ("/100%", "%", "%25"),
        ("/%zz", "%", "%25"),
        ("/%+1", "%", "%25"),
        ("/a%2bb", "%2b", "%2B"),
        ("/%41", "%41", "A"),
        ("/%7E", "%7E", "~"),
        ("/a%2Fb", "%2F", "/"),
    ] {
        let e = refusal(json!({}), &format!("{base}{path}"));
        let says = format!(
            "the url's path has `{has}`, which S3 signs as `{signs}`, so the signature would not \
             match: write it as `{signs}`"
        );
        assert_eq!(e, says, "{path}");
    }
    for (query, says) in [
        ("?versionId=SECRET+b", "the url's query has `+`"),
        ("?versionId=SECRET%", "has a `%` that starts no escape"),
        ("?versionId=SECRET%zz", "has a `%` that starts no escape"),
        ("?versionId=SECRET%FF", "is not UTF-8"),
    ] {
        let e = refusal(json!({}), &format!("{base}/k{query}"));
        assert!(e.contains(says), "{query}: {e}");
    }
}

/// The signer panics on a value that cannot be a header. So the presenter
/// refuses before it signs, and the reason does not quote the value. An error
/// would be wrong: `http_fetch` adds to it that the credential is for another
/// tool.
#[test]
fn s3_material_that_cannot_sign_is_refused() {
    let uri = "https://acme.s3.eu-west-1.amazonaws.com/k";
    for bad in [
        "SECRET\n",
        "SECRET\r\nx: y",
        "SECRET x",
        "SECRETé",
        "\0",
        "\u{7f}",
    ] {
        let key_id = material(&[("access_key_id", bad), ("secret_access_key", "s")], None);
        let e = refusal_with(json!({}), uri, key_id);
        assert!(
            e.starts_with("the credential's access key id cannot be sent in a header"),
            "{e}"
        );
        let e = refusal_with(json!({}), uri, temporary_keys(bad));
        assert!(
            e.starts_with("the credential's session token cannot be sent in a header"),
            "{e}"
        );
        // A bad `region` is refused at the declaration too.
        let config = json!({ "region": bad });
        let e = refusal(config.clone(), uri);
        assert!(e.contains("`region` is not a region name"), "{e}");
        let e = check(&S3Auth, config, &[], &[]).expect_err("the declaration");
        let e = format!("{e:#}");
        assert!(e.contains("`region` is not a region name"), "{e}");
        assert!(!e.contains("SECRET"), "{e}");
    }
    for bad in ["", "eu/west", "a,b"] {
        let e = refusal(json!({ "region": bad }), uri);
        assert!(e.contains("`region` is not a region name"), "{e}");
    }
    // The secret key is never sent, so it may hold any character.
    let odd = material(
        &[("access_key_id", KEY_ID), ("secret_access_key", "é\n")],
        None,
    );
    ask(json!({}), uri, odd).expect("the secret key may hold any character");
    let half = material(&[("access_key_id", KEY_ID)], None);
    let e = refusal_with(json!({}), uri, half);
    assert!(e.contains("no secret access key"), "{e}");
    let half = material(&[("secret_access_key", SECRET)], None);
    let e = refusal_with(json!({}), uri, half);
    assert!(e.contains("no access key id"), "{e}");
}

/// Without `endpoint`, the credential signs only for AWS's own S3 hosts. Any
/// other host could be an attacker's, and would receive a valid signature.
#[test]
fn s3_auth_covers_only_s3_hosts() {
    for (url, region) in [
        ("https://acme.s3.eu-west-1.amazonaws.com/k", "eu-west-1"),
        ("https://s3.eu-west-1.amazonaws.com/acme/k", "eu-west-1"),
        ("https://ACME.S3.EU-WEST-1.amazonaws.com/k", "eu-west-1"),
        ("https://acme.s3-eu-west-1.amazonaws.com/k", "eu-west-1"),
        ("https://s3-eu-west-1.amazonaws.com/acme/k", "eu-west-1"),
        (
            "https://acme.s3.dualstack.eu-west-1.amazonaws.com/k",
            "eu-west-1",
        ),
        (
            "https://s3.dualstack.ap-southeast-2.amazonaws.com/acme/k",
            "ap-southeast-2",
        ),
        (
            "https://acme.s3-fips.us-east-2.amazonaws.com/k",
            "us-east-2",
        ),
        (
            "https://s3-fips.dualstack.us-gov-west-1.amazonaws.com/acme/k",
            "us-gov-west-1",
        ),
        ("https://acme.s3.amazonaws.com/k", "us-east-1"),
        ("https://s3.amazonaws.com/acme/k", "us-east-1"),
        // Bucket names with a dot, or that look like a part of an S3 host.
        ("https://a.b.s3.eu-west-1.amazonaws.com/k", "eu-west-1"),
        ("https://s3.s3.eu-west-1.amazonaws.com/k", "eu-west-1"),
        (
            "https://s3.us-west-2.s3.eu-west-1.amazonaws.com/k",
            "eu-west-1",
        ),
        (
            "https://dualstack.s3.eu-west-1.amazonaws.com/k",
            "eu-west-1",
        ),
        ("https://acme.s3.eu-west-1.amazonaws.com:443/k", "eu-west-1"),
    ] {
        assert_eq!(
            signed_region(json!({}), url).as_deref(),
            Ok(region),
            "{url}"
        );
    }

    for url in [
        "https://s3.amazonaws.com.evil.com/k",
        "https://acme.s3.eu-west-1.amazonaws.com.evil.com/k",
        "https://evils3.amazonaws.com/k",
        "https://evil-s3.eu-west-1.amazonaws.com/k",
        "https://acme.evil-s3.eu-west-1.amazonaws.com/k",
        "https://s3.eu-west-1.evilamazonaws.com/k",
        "https://evil.com/s3.eu-west-1.amazonaws.com",
        "https://evil.com/?h=s3.eu-west-1.amazonaws.com",
        "https://evil.com\\@s3.eu-west-1.amazonaws.com/",
        // Load balancers. An AWS customer chooses their names.
        "https://s3-x-1.eu-west-1.elb.amazonaws.com/k",
        "https://s3.eu-west-1.elb.amazonaws.com/k",
        "https://s3-1.elb.eu-west-1.amazonaws.com/k",
        // Other services, S3 hosts that are not supported, and names that are
        // no S3 host.
        "https://abc.execute-api.eu-west-1.amazonaws.com/k",
        "https://sts.eu-west-1.amazonaws.com/",
        "https://sts.amazonaws.com/",
        "https://acme.s3-website-us-east-1.amazonaws.com/k",
        "https://acme.s3-website.eu-central-1.amazonaws.com/k",
        "https://1.s3-control.eu-west-1.amazonaws.com/k",
        "https://a.s3.eu-west-1.vpce.amazonaws.com/k",
        "https://amazonaws.com/k",
        "https://s3.dualstack.amazonaws.com/k",
        "https://s3.eu-west-1x.amazonaws.com/k",
        // With a dot at the end, the resolver and the certificate check of a
        // client see another name.
        "https://s3.eu-west-1.amazonaws.com./acme/k",
        // No https, and another port.
        "http://acme.s3.eu-west-1.amazonaws.com/k",
        "https://acme.s3.eu-west-1.amazonaws.com:8443/k",
        // Another store.
        "https://objects.acme.dev/b/k",
        "http://127.0.0.1:9000/b/k",
    ] {
        let e = refusal(json!({}), url);
        assert!(
            e.starts_with("the credential signs for AWS's S3 hosts over https"),
            "{url}: {e}"
        );
        // `endpoint` refuses an AWS host too, so the error must not suggest it
        // for one.
        let aws = Url::parse(url).expect("url").host_str().is_some_and(is_aws);
        assert_eq!(e.ends_with(OTHER_AWS_HOSTS), aws, "{url}: {e}");
        assert_eq!(e.contains("s3_auth(endpoint = ...)"), !aws, "{url}: {e}");
    }
    let e = refusal(
        json!({}),
        "https://user:SECRET@s3.eu-west-1.amazonaws.com/k",
    );
    assert!(e.contains("carries a username or password"), "{e}");

    // `region` applies to a host that names no region. It never replaces the
    // region that a host names.
    let set = json!({"region": "eu-west-3"});
    for url in [
        "https://acme.s3.amazonaws.com/k",
        "https://acme.s3.eu-west-3.amazonaws.com/k",
    ] {
        let got = signed_region(set.clone(), url);
        assert_eq!(got.as_deref(), Ok("eu-west-3"), "{url}");
    }
    assert_eq!(
        refusal(set, "https://acme.s3.eu-west-1.amazonaws.com/k"),
        "the credential's `region` is eu-west-3, but the url's host \
         https://acme.s3.eu-west-1.amazonaws.com is in eu-west-1: drop `region` from \
         `heph.aws.s3_auth`, since the host names it, or fix the url"
    );
}

/// With `endpoint`, the credential signs only for the origin of `endpoint`, and
/// for hosts one label (the bucket) under it.
#[test]
fn s3_auth_covers_only_its_endpoint() {
    let store = "https://objects.acme.dev";
    for (endpoint, url, covered) in [
        // Path and virtual addressing.
        (store, "https://objects.acme.dev/releases/k", true),
        (store, "https://releases.objects.acme.dev/k", true),
        (store, "https://OBJECTS.acme.dev/releases/k", true),
        (store, "https://objects.acme.dev:443/releases/k", true),
        // An endpoint with a path covers its whole origin.
        (
            "https://objects.acme.dev/storage/s3",
            "https://objects.acme.dev/storage/s3/b/k",
            true,
        ),
        (
            "https://objects.acme.dev/storage/s3",
            "https://objects.acme.dev/other",
            true,
        ),
        // Similar names, a sibling, a parent, and more than one label.
        (store, "https://evilobjects.acme.dev/k", false),
        (store, "https://objects.acme.dev.evil.com/k", false),
        (store, "https://other.acme.dev/k", false),
        (store, "https://acme.dev/k", false),
        (store, "https://a.b.objects.acme.dev/k", false),
        (store, "https://.objects.acme.dev/k", false),
        (store, "https://objects.acme.dev./k", false),
        (store, "https://evil.com/objects.acme.dev", false),
        // The port and the scheme must be the endpoint's.
        (store, "https://objects.acme.dev:8443/k", false),
        (store, "http://objects.acme.dev/k", false),
        (
            "https://objects.acme.dev:8443",
            "https://objects.acme.dev:8443/b/k",
            true,
        ),
        (
            "https://objects.acme.dev:8443",
            "https://b.objects.acme.dev:8443/k",
            true,
        ),
        (
            "https://objects.acme.dev:8443",
            "https://objects.acme.dev/b/k",
            false,
        ),
        // `endpoint` replaces AWS's hosts.
        (store, "https://b.s3.eu-west-1.amazonaws.com/k", false),
        // A loopback host may use http, but a name under it is not loopback.
        ("http://127.0.0.1:9000", "http://127.0.0.1:9000/b/k", true),
        ("http://localhost:9000", "http://localhost:9000/b/k", true),
        ("http://[::1]:9000", "http://[::1]:9000/b/k", true),
        ("http://localhost:9000", "http://b.localhost:9000/k", false),
        ("http://127.0.0.1:9000", "https://127.0.0.1:9000/k", false),
        ("http://127.0.0.1:9000", "http://127.0.0.2:9000/k", false),
    ] {
        let got = signed_region(json!({ "endpoint": endpoint }), url);
        if covered {
            assert_eq!(got.as_deref(), Ok(DEFAULT_REGION), "{endpoint} for {url}");
        } else {
            let e = got.expect_err(url);
            assert!(e.starts_with("the credential signs for "), "{url}: {e}");
        }
    }
    assert_eq!(
        refusal(json!({"endpoint": store}), "https://evil.com/k?t=SECRET"),
        "the credential signs for https://objects.acme.dev and a bucket name directly under its \
         host, not for https://evil.com: that is the `endpoint` of its `heph.aws.s3_auth`"
    );
    let named = json!({"endpoint": store, "region": "auto"});
    let got = signed_region(named, "https://objects.acme.dev/b/k");
    assert_eq!(got.as_deref(), Ok("auto"));

    // These are refused at the declaration. No error quotes what may be a
    // password.
    for (endpoint, says) in [
        ("objects.acme.dev", "is not a URL"),
        ("", "is not a URL"),
        ("https://", "is not a URL"),
        ("https://u:SECRET@objects.acme.dev", "username or password"),
        ("https://objects.acme.dev?k=SECRET", "a query or a fragment"),
        ("https://objects.acme.dev#SECRET", "a query or a fragment"),
        ("http://objects.acme.dev", "use https"),
        ("ftp://objects.acme.dev", "use https"),
        ("file:///SECRET", "has no host"),
        ("https://s3.eu-west-1.amazonaws.com", "leave `endpoint` out"),
        ("https://b.s3-accelerate.amazonaws.com", OTHER_AWS_HOSTS),
        ("https://amazonaws.com.", "names an AWS host"),
    ] {
        let e = check(&S3Auth, json!({ "endpoint": endpoint }), &[], &[]).expect_err(endpoint);
        let e = format!("{e:#}");
        assert!(e.contains(says), "{endpoint}: {e}");
        assert!(!e.contains("SECRET"), "{e}");
    }
}

/// A BUILD file may set exactly the settings that the presenter decodes. A
/// consumer gets no variable and no file.
#[test]
fn s3_auth_presents_nothing() {
    assert_helper_fields_decode::<S3Config>(&s3_helper_fields());
    let req = present_req("//auth:s3", json!({}), &keys());
    let rendered = PresenterNow::present(&S3Auth, &req).expect("present");
    assert_eq!(rendered, Rendered::default());
}
