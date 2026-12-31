#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use hcore::htvalue::Value;
use hplugin::credential::RespondRequest;
use hplugin::credential::declare::testing::{assert_pure_across_environments, canonical};
use hplugin::credential::kit::testing::PresenterNow;
use hplugin::credential::kit::{HttpHelperAnswer, HttpHelperRequest, parse_http_helper_answer};

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

/// Calls the function with `name = "f"`, the strings of `args`, and `more`.
fn declare(args: &[(&str, &str)], more: &[(&str, Value)]) -> Result<FnOutcome, String> {
    let named = args
        .iter()
        .map(|(k, v)| (*k, s(v)))
        .chain(more.iter().cloned())
        .chain([("name", s("f"))])
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let args = FnArgs {
        named,
        ..FnArgs::default()
    };
    s3_object("pkg", &args).map_err(|e| format!("{e:#}"))
}

/// An option of the first declared target, which is the fetch.
fn option(outcome: &FnOutcome, key: &str) -> Option<Value> {
    outcome.targets().first()?.config.get(key).cloned()
}

fn url(args: &[(&str, &str)]) -> Result<String, String> {
    match option(&declare(args, &[])?, "url") {
        Some(Value::String(url)) => Ok(url),
        other => panic!("the fetch has no url: {other:?}"),
    }
}

const REGION: (&str, &str) = ("region", "eu-west-1");
const STORE: (&str, &str) = ("endpoint", "https://objects.acme.dev");
const VIRTUAL: (&str, &str) = ("addressing", "virtual");

/// Each form of `uri` gives the object's URL, or an error that quotes no secret.
#[test]
fn a_uri_gives_the_url_or_a_refusal() {
    let aws = "https://b-1.s3.eu-west-1.amazonaws.com";
    for (uri, want) in [
        ("s3://b-1/tool", format!("{aws}/tool")),
        ("s3://b-1/a/b.tar.gz", format!("{aws}/a/b.tar.gz")),
        // Unreserved characters stay as they are. The key is not decoded, so
        // `%` stands for itself.
        ("s3://b-1/A-z0.9_~", format!("{aws}/A-z0.9_~")),
        ("s3://b-1/100%", format!("{aws}/100%25")),
        ("s3://b-1/a%2Fb", format!("{aws}/a%252Fb")),
        ("s3://b-1/%2e%2e/x", format!("{aws}/%252e%252e/x")),
        ("s3://b-1/a b+c", format!("{aws}/a%20b%2Bc")),
        ("s3://b-1/k=v&w,x", format!("{aws}/k%3Dv%26w%2Cx")),
        ("s3://b-1/é", format!("{aws}/%C3%A9")),
        ("s3://b-1/a#b", format!("{aws}/a%23b")),
        ("s3://b-1/a@b:c", format!("{aws}/a%40b%3Ac")),
        ("s3://b-1/a\\b\nc", format!("{aws}/a%5Cb%0Ac")),
        // Slashes and dots in the key stay as they are.
        ("s3://b-1//a//b", format!("{aws}//a//b")),
        ("s3://b-1/.a/..b/c..", format!("{aws}/.a/..b/c..")),
        // AWS's certificate does not cover a bucket with a dot in the host.
        (
            "s3://my.bucket/tool",
            "https://s3.eu-west-1.amazonaws.com/my.bucket/tool".to_string(),
        ),
    ] {
        assert_eq!(url(&[("uri", uri), REGION]), Ok(want), "{uri}");
    }

    let no_object = "names a bucket and no object";
    let not_a_bucket = "not a bucket name";
    let not_awss = "not the name of an AWS bucket";
    let resolved = "`.` or `..` segment";
    for (uri, says) in [
        ("", "`uri`"),
        ("b/tool", "must be `s3://bucket/key`"),
        ("https://b.example/tool", "must be `s3://bucket/key`"),
        ("gs://b/tool", "must be `s3://bucket/key`"),
        ("s3://", "names no bucket"),
        ("s3:///tool", "names no bucket"),
        ("s3://b-1", no_object),
        ("s3://b-1/", no_object),
        ("s3://b-1/dir/", "ends with `/`"),
        ("s3://b-1/.", resolved),
        ("s3://b-1/a/../b", resolved),
        ("s3://b-1/./a", resolved),
        ("s3://b-1/tool?X-Amz-Signature=SECRET", "takes no query"),
        ("s3://b-1?x=SECRET", "takes no query"),
        // A bucket must not change which host the URL names.
        ("s3://user:SECRET@b-1/tool", not_a_bucket),
        ("s3://evil.example:443/tool", not_a_bucket),
        ("s3://evil.example#/tool", not_a_bucket),
        ("s3://evil.example\\/tool", not_a_bucket),
        ("s3://b%2F/tool", not_a_bucket),
        ("s3://b 1/tool", not_a_bucket),
        ("s3://bé1/tool", not_a_bucket),
        ("s3://../tool", not_a_bucket),
        ("s3://./tool", not_a_bucket),
        ("s3://Bucket/tool", not_awss),
        ("s3://a_b/tool", not_awss),
        ("s3://ab/tool", not_awss),
        ("s3://-ab/tool", not_awss),
        ("s3://ab-/tool", not_awss),
        ("s3://a..b/tool", not_awss),
        ("s3://.ab/tool", not_awss),
        ("s3://ab./tool", not_awss),
    ] {
        let e = url(&[("uri", uri), REGION]).expect_err(uri);
        assert!(e.contains(says), "{uri}: {e}");
        assert!(!e.contains("SECRET"), "{uri}: {e}");
    }
    let long = format!("s3://{}/tool", "b".repeat(64));
    let e = url(&[("uri", &long), REGION]).expect_err("64 characters");
    assert!(e.contains(not_awss), "{e}");
}

#[test]
fn the_server_is_a_region_or_an_endpoint() {
    let uri = ("uri", "s3://releases/tool");
    let at = |endpoint, more: &[(&str, &str)]| {
        url(&[&[uri, ("endpoint", endpoint)], more].concat()).unwrap_or_else(|e| panic!("{e}"))
    };
    for (endpoint, path, virtual_) in [
        (
            "https://objects.acme.dev",
            "https://objects.acme.dev/releases/tool",
            "https://releases.objects.acme.dev/tool",
        ),
        (
            "https://OBJECTS.acme.dev/",
            "https://objects.acme.dev/releases/tool",
            "https://releases.objects.acme.dev/tool",
        ),
        (
            "https://objects.acme.dev:8443/storage/s3/",
            "https://objects.acme.dev:8443/storage/s3/releases/tool",
            "https://releases.objects.acme.dev:8443/storage/s3/tool",
        ),
        // AWS serves its Chinese regions from another domain.
        (
            "https://s3.cn-north-1.amazonaws.com.cn",
            "https://s3.cn-north-1.amazonaws.com.cn/releases/tool",
            "https://releases.s3.cn-north-1.amazonaws.com.cn/tool",
        ),
    ] {
        assert_eq!(at(endpoint, &[]), path);
        assert_eq!(at(endpoint, &[("addressing", "path")]), path);
        assert_eq!(at(endpoint, &[VIRTUAL]), virtual_);
    }
    assert_eq!(
        at("http://127.0.0.1:9000", &[]),
        "http://127.0.0.1:9000/releases/tool"
    );
    // AWS's rules for a bucket's name do not apply to another store.
    assert_eq!(
        url(&[("uri", "s3://My_Bucket.1/tool"), STORE]).as_deref(),
        Ok("https://objects.acme.dev/My_Bucket.1/tool")
    );

    let cannot = "cannot be the first label of a host";
    let refused: &[(&[(&str, &str)], &str)] = &[
        (&[uri], "`region` is required"),
        (&[uri, REGION, STORE], "remove `region` here"),
        (&[uri, REGION, VIRTUAL], "only with `endpoint`"),
        (
            &[uri, STORE, ("addressing", "host")],
            "\"path\" or \"virtual\"",
        ),
        (&[uri, ("region", "")], "not an AWS region"),
        (
            &[uri, ("region", "eu-west-1.evil.example/")],
            "not an AWS region",
        ),
        (&[uri, ("region", "EU-WEST-1")], "not an AWS region"),
        (
            &[uri, ("region", "cn-north-1")],
            "`endpoint = \"https://s3.cn-north-1.amazonaws.com.cn\"`",
        ),
        // The function does not know the domains of these regions.
        (&[uri, ("region", "eusc-de-east-1")], "`endpoint`, S3's"),
        (&[uri, ("region", "us-iso-east-1")], "`endpoint`, S3's"),
        (&[uri, ("region", "us-isob-east-1")], "`endpoint`, S3's"),
        // `s3_auth` has the same rules for `endpoint`. Its tests cover them all.
        (
            &[uri, ("endpoint", "https://u:SECRET@objects.acme.dev")],
            "username or password",
        ),
        (
            &[uri, ("endpoint", "https://objects.acme.dev/a+b")],
            "`endpoint`",
        ),
        // No credential signs for a bucket's host over http.
        (
            &[uri, ("endpoint", "http://localhost:9000"), VIRTUAL],
            "use `addressing = \"path\"`",
        ),
        (
            &[uri, ("endpoint", "https://127.0.0.1:9000"), VIRTUAL],
            "an IP address",
        ),
        (
            &[uri, ("endpoint", "https://[::1]:9000"), VIRTUAL],
            "an IP address",
        ),
        (&[("uri", "s3://my.bucket/tool"), STORE, VIRTUAL], cannot),
        (&[("uri", "s3://My_Bucket/tool"), STORE, VIRTUAL], cannot),
        (&[uri, REGION, ("version_id", "null")], "`version_id`"),
        (&[uri, REGION, ("version_id", "")], "must not be empty"),
    ];
    for (args, says) in refused {
        let e = url(args).expect_err(says);
        assert!(e.contains(says), "{args:?}: {e}");
        assert!(!e.contains("SECRET"), "{args:?}: {e}");
    }
}

#[test]
fn a_version_is_in_the_query() {
    let uri = ("uri", "s3://releases/tool");
    for (version, sent) in [
        ("3sL4kqtJlcpXroDTDmJ.rmSpXd3dIbrHY", None),
        ("a/b+c=&d", Some("a%2Fb%2Bc%3D%26d")),
        ("NULL", None),
    ] {
        assert_eq!(
            url(&[uri, REGION, ("version_id", version)]),
            Ok(format!(
                "https://releases.s3.eu-west-1.amazonaws.com/tool?versionId={}",
                sent.unwrap_or(version)
            ))
        );
    }
}

/// `s3_auth` signs every URL that `s3_object` writes, and the store accepts the
/// signature. The credential needs no setting except the store's address.
#[test]
fn s3_auth_signs_what_s3_object_writes() {
    let local = ("endpoint", "http://127.0.0.1:9000/storage/s3");
    for (bucket, server) in [
        ("b-1", vec![REGION]),
        ("my.bucket", vec![REGION]),
        ("b-1", vec![STORE]),
        ("b-1", vec![STORE, VIRTUAL]),
        ("My_Bucket", vec![local]),
    ] {
        for key in ["tool", "/a b//100%+é.tar.gz", "a#b=c&d,e'(f)*!~@:;$[]"] {
            let uri = format!("s3://{bucket}/{key}");
            let mut args = server.clone();
            args.extend([("uri", uri.as_str()), ("version_id", "a/b+c")]);
            let url = url(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let endpoint = server.iter().find(|(k, _)| *k == "endpoint");
            let req = RespondRequest {
                operation: None,
                stdin: HttpHelperRequest::new(&url).encode().expect("encode"),
                material: crate::s3::tests::keys(),
                config: Some(match endpoint {
                    Some((_, endpoint)) => serde_json::json!({ "endpoint": endpoint }),
                    None => serde_json::json!({}),
                }),
            };
            let answer = PresenterNow::respond(&crate::s3::S3Auth, &req)
                .and_then(|answer| parse_http_helper_answer(&answer))
                .unwrap_or_else(|e| panic!("{url}: {e:#}"));
            let answer = match answer {
                HttpHelperAnswer::Headers(headers) => headers,
                HttpHelperAnswer::Refused(reason) => panic!("{url} is refused: {reason}"),
            };
            let region = endpoint.map_or("eu-west-1", |_| "us-east-1");
            crate::s3::tests::assert_verifies(&url, &answer, region);
        }
    }
}

/// The whole config is compared. An option that the caller did not ask for
/// would change the key of every file already cached.
#[test]
fn s3_object_declares_the_fetch_and_the_extract() {
    let uri = ("uri", "s3://b-1/a/100% tool.tar.gz");
    let credentials = Value::List(vec![s("//auth:s3")]);
    let out = declare(
        &[uri, REGION],
        &[
            ("credentials", credentials.clone()),
            ("unpinned", Value::Bool(true)),
        ],
    )
    .expect("declared");
    assert_eq!(canonical(out.value()), "//pkg:f");
    let [fetch] = out.targets() else {
        panic!("expected one target, got {:?}", out.targets());
    };
    assert_eq!(fetch.driver, "http_fetch");
    let config = canonical(&Value::Map(fetch.config.clone()));
    assert_eq!(
        config,
        serde_json::json!({
            "url": "https://b-1.s3.eu-west-1.amazonaws.com/a/100%25%20tool.tar.gz",
            "headers": {"Accept-Encoding": "identity"},
            "credentials": ["//auth:s3"],
            "unpinned": true,
            "out": "100% tool.tar.gz",
        })
    );

    let out = declare(&[uri, REGION], &[("extract", Value::Bool(true))]).expect("declared");
    let declared: Vec<_> = out
        .targets()
        .iter()
        .map(|t| (t.name.as_str(), t.driver.as_str()))
        .collect();
    assert_eq!(
        declared,
        [("f_archive", "http_fetch"), ("f", "archive.extract")]
    );
    assert_eq!(option(&out, "unpinned"), None);
}

/// The same arguments give the same declaration, whatever AWS identity and
/// region the machine has.
#[test]
fn s3_object_is_pure() {
    const BAIT: &[(&str, &str)] = &[
        ("AWS_REGION", "heph-purity-1"),
        ("AWS_ACCESS_KEY_ID", "heph-purity"),
        ("AWS_SECRET_ACCESS_KEY", "heph-purity"),
        ("AWS_ENDPOINT_URL_S3", "https://heph-purity.example"),
    ];
    assert_pure_across_environments("s3_object::tests::s3_object_is_pure", BAIT, || {
        let out = declare(&[("uri", "s3://b-1/tool"), REGION], &[]).expect("declared");
        canonical(&Value::Map(out.targets()[0].config.clone()))
    });
}
