use super::*;
use hplugin::credential::declare::testing::{assert_pure_across_environments, call, canonical};
use serde_json::json;

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

/// The outcome of a call with these arguments beside `name = "f"`.
fn declare(args: &[(&str, Value)]) -> Result<FnOutcome, String> {
    let named = args
        .iter()
        .cloned()
        .chain([("name", s("f"))])
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let args = FnArgs {
        named,
        ..FnArgs::default()
    };
    gcs_object("pkg", &args).map_err(|e| format!("{e:#}"))
}

fn url(args: &[(&str, Value)]) -> Result<String, String> {
    match declare(args)?.targets()[0].config.get("url") {
        Some(Value::String(url)) => Ok(url.clone()),
        other => Err(format!("no url: {other:?}")),
    }
}

/// Each `uri` gives the URL beside it, or a refusal with the text beside it.
#[test]
fn uri_table() {
    for (uri, path) in [
        ("gs://b-1/tool", "b-1/tool"),
        ("gs://b-1/a/b.tar.gz", "b-1/a/b.tar.gz"),
        // A bucket named after a domain, and one with `_`.
        ("gs://tools.acme.dev/x", "tools.acme.dev/x"),
        ("gs://a_b/x", "a_b/x"),
        // Unreserved characters stay. The name is not decoded first.
        ("gs://b-1/A-z0.9_~", "b-1/A-z0.9_~"),
        ("gs://b-1/100%", "b-1/100%25"),
        ("gs://b-1/a%2Fb", "b-1/a%252Fb"),
        ("gs://b-1/%2e%2e/x", "b-1/%252e%252e/x"),
        ("gs://b-1/a b+c", "b-1/a%20b%2Bc"),
        ("gs://b-1/k=v&w,x", "b-1/k%3Dv%26w%2Cx"),
        ("gs://b-1/é", "b-1/%C3%A9"),
        ("gs://b-1/a@b:c", "b-1/a%40b%3Ac"),
        ("gs://b-1/a\\b\nc", "b-1/a%5Cb%0Ac"),
        // A `#` is part of the name and does not start a generation.
        ("gs://b-1/tool#17", "b-1/tool%2317"),
        // Repeated slashes stay.
        ("gs://b-1//a//b", "b-1//a//b"),
        ("gs://b-1/.a/..b/c..", "b-1/.a/..b/c.."),
    ] {
        assert_eq!(
            url(&[("uri", s(uri))]),
            Ok(format!("https://storage.googleapis.com/{path}")),
            "{uri}"
        );
    }

    let form = "must be `gs://bucket/object`";
    let no_object = "names a bucket and no object";
    let not_a_bucket = "not a bucket name";
    let resolved = "`.` or `..` segment";
    for (uri, says) in [
        ("", "`uri`"),
        ("b/tool", form),
        ("s3://b/tool", form),
        ("GS://b/tool", form),
        ("https://storage.googleapis.com/b/tool", form),
        ("gs://", "names no bucket"),
        ("gs:///tool", "names no bucket"),
        ("gs://b-1", no_object),
        ("gs://b-1/", no_object),
        ("gs://b-1/dir/", "ends with `/`"),
        ("gs://b-1/.", resolved),
        ("gs://b-1/a/../b", resolved),
        (
            "gs://b-1/tool?X-Goog-Signature=SECRET",
            "named with `generation`",
        ),
        ("gs://b-1?x=SECRET", "takes no query"),
        ("gs://b-1/a?b", "no object with a `?` in its name"),
        // Nothing in the bucket may end the path's first segment.
        ("gs://user:SECRET@b-1/tool", not_a_bucket),
        ("gs://b-1#/tool", not_a_bucket),
        ("gs://b-1\\/tool", not_a_bucket),
        ("gs://b%2F/tool", not_a_bucket),
        ("gs://b 1/tool", not_a_bucket),
        ("gs://bé1/tool", not_a_bucket),
        ("gs://../tool", not_a_bucket),
        ("gs://./tool", not_a_bucket),
    ] {
        let e = url(&[("uri", s(uri))]).expect_err(uri);
        assert!(e.contains(says), "{uri}: {e}");
        assert!(!e.contains("SECRET"), "{uri}: {e}");
    }
}

/// A number and its digits give the same URL. Anything else is refused, so it
/// cannot reach the query.
#[test]
fn a_generation_is_in_the_query() {
    let with = |generation| url(&[("uri", s("gs://b-1/tool")), ("generation", generation)]);
    let want = "https://storage.googleapis.com/b-1/tool?generation=1712345678901234";
    assert_eq!(with(s("1712345678901234")).as_deref(), Ok(want));
    assert_eq!(with(Value::Int(1_712_345_678_901_234)).as_deref(), Ok(want));
    assert_eq!(
        with(Value::Null()).as_deref(),
        Ok("https://storage.googleapis.com/b-1/tool")
    );
    for refused in [
        s(""),
        s("0"),
        s("017"),
        s("+17"),
        s(" 17"),
        s("17&alt=media"),
        s("#17"),
        s("latest"),
        s("99999999999999999999"),
        Value::Int(-17),
        Value::Int(0),
        Value::Bool(true),
    ] {
        let e = with(refused.clone()).expect_err("not a generation");
        assert!(e.contains("generation"), "{refused:?}: {e}");
    }
}

/// Given the same `endpoint`, `gcs_auth` covers exactly the server that
/// `gcs_object` downloads from.
#[test]
fn an_endpoint_is_another_server() {
    let auth = |endpoint: Option<&str>| {
        let args: Vec<_> = endpoint.map(|e| ("endpoint", s(e))).into_iter().collect();
        call(&auth_def("gcp"), &args)
            .map(|v| canonical(&v)["helper"]["hosts"].clone())
            .map_err(|e| format!("{e:#}"))
    };
    for (endpoint, base, host) in [
        (
            "https://storage.europe-west3.rep.googleapis.com",
            "https://storage.europe-west3.rep.googleapis.com",
            "storage.europe-west3.rep.googleapis.com",
        ),
        (
            "https://GCS.acme.dev:8443/mirror/",
            "https://gcs.acme.dev:8443/mirror",
            "gcs.acme.dev:8443",
        ),
        (
            "https://gcs.acme.dev:443",
            "https://gcs.acme.dev",
            "gcs.acme.dev",
        ),
        (
            "http://127.0.0.1:4443",
            "http://127.0.0.1:4443",
            "127.0.0.1:4443",
        ),
        ("http://[::1]:4443", "http://[::1]:4443", "[::1]:4443"),
    ] {
        assert_eq!(
            url(&[("uri", s("gs://b-1/a b")), ("endpoint", s(endpoint))]),
            Ok(format!("{base}/b-1/a%20b"))
        );
        assert_eq!(auth(Some(endpoint)), Ok(json!([host])), "{endpoint}");
    }
    assert_eq!(auth(None), Ok(json!(["storage.googleapis.com"])));

    for (endpoint, says) in [
        ("", "`endpoint`"),
        ("gcs.acme.dev", "is not a URL"),
        ("http://gcs.acme.dev", "use https"),
        ("https://u:SECRET@gcs.acme.dev", "username or password"),
        ("https://gcs.acme.dev?t=SECRET", "a query or a fragment"),
        ("https://gcs.acme.dev#SECRET", "a query or a fragment"),
        // The address for browsers answers with a sign-in page.
        (
            "https://storage.cloud.google.com",
            "leave `endpoint` out to download from `https://storage.googleapis.com`",
        ),
        (
            "https://Storage.Cloud.Google.com./x",
            "leave `endpoint` out",
        ),
    ] {
        let object = url(&[("uri", s("gs://b-1/tool")), ("endpoint", s(endpoint))]);
        for e in [
            object.expect_err(endpoint),
            auth(Some(endpoint)).expect_err(endpoint),
        ] {
            assert!(e.contains(says), "{endpoint}: {e}");
            assert!(!e.contains("SECRET"), "{endpoint}: {e}");
        }
    }
}

/// The whole config is compared, because every key in it is hashed. An extra
/// key would move the key of every object already cached.
#[test]
fn gcs_object_declares_the_fetch_and_the_extract() {
    let uri = ("uri", s("gs://b-1/a/100% tool.tar.gz"));
    let out = declare(&[
        uri.clone(),
        ("credentials", Value::List(vec![s("//auth:gcs")])),
        ("unpinned", Value::Bool(true)),
    ])
    .expect("declared");
    assert_eq!(canonical(out.value()), "//pkg:f");
    let [fetch] = out.targets() else {
        panic!("one target: {:?}", out.targets());
    };
    assert_eq!(fetch.driver, "http_fetch");
    assert_eq!(
        canonical(&Value::Map(fetch.config.clone())),
        json!({
            "url": "https://storage.googleapis.com/b-1/a/100%25%20tool.tar.gz",
            "headers": {"Accept-Encoding": "gzip"},
            "credentials": ["//auth:gcs"],
            "unpinned": true,
            "out": "100% tool.tar.gz",
        })
    );

    let out = declare(&[uri, ("extract", Value::Bool(true))]).expect("declared");
    let declared: Vec<_> = out
        .targets()
        .iter()
        .map(|t| (t.name.as_str(), t.driver.as_str()))
        .collect();
    assert_eq!(
        declared,
        [("f_archive", "http_fetch"), ("f", "archive.extract")]
    );
}

/// The Google identity and the emulator of the machine do not change the
/// declaration.
#[test]
fn gcs_object_is_pure() {
    const BAIT: &[(&str, &str)] = &[
        ("STORAGE_EMULATOR_HOST", "http://127.0.0.1:1"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "/nonexistent/heph-purity"),
        ("CLOUDSDK_AUTH_ACCESS_TOKEN", "heph-purity"),
    ];
    assert_pure_across_environments("gcs_object::tests::gcs_object_is_pure", BAIT, || {
        let out = declare(&[("uri", s("gs://b-1/tool"))]).expect("declared");
        canonical(&Value::Map(out.targets()[0].config.clone()))
    });
}
