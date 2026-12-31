use super::*;
use hplugin::credential::declare::testing::{
    assert_pure_across_environments, call_with, canonical,
};
use serde_json::json;

const HOST: &str = "https://acmetools.blob.core.windows.net";

/// Account names at the limits of what Azure allows.
const ACCOUNTS: [&str; 3] = ["abc", "abcdefghijklmnopqrstuvwx", "acme2024"];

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
    blob("pkg", &args).map_err(|e| format!("{e:#}"))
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
    let long = "a".repeat(63);
    for (container, name, path) in [
        ("releases", "tool", "releases/tool"),
        ("r-1-x", "a/b.tar.gz", "r-1-x/a/b.tar.gz"),
        ("123", "x", "123/x"),
        (long.as_str(), "x", &format!("{long}/x")),
        // The system containers.
        ("$root", "tool", "$root/tool"),
        ("$web", "a/index.html", "$web/a/index.html"),
        // Unreserved characters stay. The name is not decoded first.
        ("releases", "A-z0.9_~", "releases/A-z0.9_~"),
        ("releases", "100%", "releases/100%25"),
        ("releases", "a%2Fb", "releases/a%252Fb"),
        ("releases", "%2e%2e/x", "releases/%252e%252e/x"),
        ("releases", "a b+c", "releases/a%20b%2Bc"),
        ("releases", "é", "releases/%C3%A9"),
        // Only an `@` before the first `/` ends the container.
        ("releases", "a@b:c", "releases/a%40b%3Ac"),
        ("releases", "a\\b\nc", "releases/a%5Cb%0Ac"),
        ("releases", "tool#17", "releases/tool%2317"),
        // Repeated slashes stay.
        ("releases", "/a//b", "releases//a//b"),
    ] {
        let uri = format!("az://{container}@acmetools.blob.core.windows.net/{name}");
        assert_eq!(
            url(&[("uri", s(&uri))]),
            Ok(format!("{HOST}/{path}")),
            "{uri}"
        );
        // The blob's own URL names the same blob, and gives the same key.
        assert_eq!(
            url(&[("uri", s(&format!("{HOST}/{path}")))]),
            Ok(format!("{HOST}/{path}")),
            "{uri} as a URL"
        );
    }
    // An https URL is decoded once, then encoded.
    for (path, want) in [
        ("%24web/x", "$web/x"),
        ("releases/a+b@c", "releases/a%2Bb%40c"),
        ("releases/é", "releases/%C3%A9"),
        ("releases/a%2fb", "releases/a/b"),
        ("releases/a%3Fb", "releases/a%3Fb"),
        ("releases/100%", "releases/100%25"),
    ] {
        assert_eq!(
            url(&[("uri", s(&format!("{HOST}/{path}")))]),
            Ok(format!("{HOST}/{want}")),
            "{path}"
        );
    }
    // The shortest account name, the longest, and one with digits.
    for account in ACCOUNTS {
        let server = format!("https://{account}.blob.core.windows.net");
        assert_eq!(
            url(&[(
                "uri",
                s(&format!("az://c-1@{account}.blob.core.windows.net/x"))
            )]),
            Ok(format!("{server}/c-1/x"))
        );
        assert_eq!(
            url(&[("uri", s(&format!("{server}/c-1/x")))]),
            Ok(format!("{server}/c-1/x"))
        );
    }

    let form = "must be `az://container@account.blob.core.windows.net/blob`";
    let not_the_host = "the host in `uri` is not";
    let no_account = "names no account";
    let no_blob = "names no blob";
    let not_a_container = "not a container name";
    let resolved = "`.` or `..` segment";
    let query = "no SAS";
    let too_long = format!("az://{long}a@acmetools.blob.core.windows.net/x");
    for (uri, says) in [
        ("", "`uri`"),
        ("releases/tool", form),
        ("s3://releases/tool", form),
        ("abfss://releases@acmetools.dfs.core.windows.net/x", form),
        ("AZ://releases@acmetools.blob.core.windows.net/x", form),
        ("http://acmetools.blob.core.windows.net/releases/x", form),
        // An account's name, and the host it is in.
        ("az://releases/tool", no_account),
        ("az://releases/tool@acmetools", no_account),
        (
            "az://acmetools.blob.core.windows.net/releases/x",
            no_account,
        ),
        ("az://releases@acmetools/x", not_the_host),
        ("az://releases@.blob.core.windows.net/x", not_the_host),
        ("az://releases@ab.blob.core.windows.net/x", not_the_host),
        (
            "az://releases@abcdefghijklmnopqrstuvwxy.blob.core.windows.net/x",
            not_the_host,
        ),
        (
            "az://releases@AcmeTools.blob.core.windows.net/x",
            not_the_host,
        ),
        (
            "az://releases@acme-tools.blob.core.windows.net/x",
            not_the_host,
        ),
        (
            "az://releases@acme.tools.blob.core.windows.net/x",
            not_the_host,
        ),
        (
            "az://releases@acmetools.dfs.core.windows.net/x",
            not_the_host,
        ),
        // The address of another cloud goes in `endpoint`, not here.
        (
            "az://releases@acmetools.blob.core.chinacloudapi.cn/x",
            "keep `<account>.blob.core.windows.net` in `uri`, and give the other cloud's address \
             in `endpoint`",
        ),
        (
            "az://releases@acmetools.blob.core.windows.net./x",
            not_the_host,
        ),
        (
            "az://releases@acmetools.blob.core.windows.net.evil.com/x",
            not_the_host,
        ),
        // An `@` or a `:` in the wrong place.
        (
            "az://releases@acmetools.blob.core.windows.net:443/x",
            not_the_host,
        ),
        (
            "az://releases@SECRET@acmetools.blob.core.windows.net/x",
            not_the_host,
        ),
        (
            "az://releases:SECRET@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "https://u:SECRET@acmetools.blob.core.windows.net/c/x",
            not_the_host,
        ),
        (
            "https://acmetools.blob.core.windows.net@evil.com/c/x",
            not_the_host,
        ),
        (
            "https://acmetools.blob.core.windows.net:443/c/x",
            not_the_host,
        ),
        // Containers.
        ("az://@acmetools.blob.core.windows.net/x", not_a_container),
        ("az://ab@acmetools.blob.core.windows.net/x", not_a_container),
        (too_long.as_str(), not_a_container),
        (
            "az://Releases@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "az://a--b@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "az://-ab@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "az://ab-@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "az://a.b@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "az://a#b@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        ("az://$@acmetools.blob.core.windows.net/x", not_a_container),
        (
            "az://$$web@acmetools.blob.core.windows.net/x",
            not_a_container,
        ),
        (
            "https://acmetools.blob.core.windows.net//x",
            not_a_container,
        ),
        (
            "https://acmetools.blob.core.windows.net/a%2Fb/x",
            not_a_container,
        ),
        // Blobs.
        ("az://releases@acmetools.blob.core.windows.net", no_blob),
        ("az://releases@acmetools.blob.core.windows.net/", no_blob),
        ("https://acmetools.blob.core.windows.net", no_blob),
        (
            "https://acmetools.blob.core.windows.net/tool.zip",
            "is `$root`",
        ),
        (
            "az://releases@acmetools.blob.core.windows.net/d/",
            "ends with `/`",
        ),
        (
            "az://releases@acmetools.blob.core.windows.net/a/../b",
            resolved,
        ),
        (
            "https://acmetools.blob.core.windows.net/releases/./b",
            resolved,
        ),
        (
            "https://acmetools.blob.core.windows.net/releases/%2E%2e/b",
            resolved,
        ),
        (
            "https://acmetools.blob.core.windows.net/releases/%ff",
            "not UTF-8",
        ),
        (
            "https://acmetools.blob.core.windows.net/releases/x#SECRET",
            "`%23`",
        ),
        // A SAS.
        (
            "https://acmetools.blob.core.windows.net/releases/x?sv=2023&sig=SECRET",
            query,
        ),
        (
            "az://releases@acmetools.blob.core.windows.net/x?sig=SECRET",
            query,
        ),
        (
            "az://releases@acmetools.blob.core.windows.net?sig=SECRET",
            query,
        ),
        ("az://releases?sig=SECRET", query),
    ] {
        let e = url(&[("uri", s(uri))]).expect_err(uri);
        assert!(e.contains(says), "{uri}: {e}");
        assert!(!e.contains("SECRET"), "{uri}: {e}");
    }
}

/// Only a version as Azure writes it is taken, so nothing else can reach the
/// query.
#[test]
fn a_version_is_in_the_query() {
    let with = |version| {
        let uri = s("az://releases@acmetools.blob.core.windows.net/tool");
        url(&[("uri", uri), ("version_id", version)])
    };
    assert_eq!(
        with(s("2024-05-01T10:20:30.1234567Z")),
        Ok(format!(
            "{HOST}/releases/tool?versionid=2024-05-01T10%3A20%3A30.1234567Z"
        ))
    );
    assert_eq!(with(Value::Null()), Ok(format!("{HOST}/releases/tool")));
    for refused in [
        s(""),
        s("null"),
        s("2024-05-01"),
        s("2024-05-01T10:20:30Z"),
        s("2024-05-01T10:20:30.1234567z"),
        s("2024-05-01T10:20:30.1234567Z&comp=metadata"),
        s("2024-05-01T10%3A20%3A30.1234567Z"),
        s("２024-05-01T10:20:30.12345Z"),
        Value::Int(17),
    ] {
        let e = with(refused.clone()).expect_err("not a version");
        assert!(e.contains("version_id"), "{refused:?}: {e}");
    }
}

/// Given the same `endpoint`, `blob_auth` covers exactly the server that `blob`
/// downloads from.
#[test]
fn an_endpoint_is_another_server() {
    let uri = |name: &str| {
        s(&format!(
            "az://releases@acmetools.blob.core.windows.net/{name}"
        ))
    };
    let auth = |endpoint: Option<&str>| {
        let args: Vec<_> = endpoint.map(|e| ("endpoint", s(e))).into_iter().collect();
        call_with(&auth_def("azure"), vec![s("acmetools")], &args)
            .map(|v| canonical(&v)["helper"]["hosts"].clone())
            .map_err(|e| format!("{e:#}"))
    };
    for (endpoint, base, host) in [
        (
            "https://acmetools.blob.core.chinacloudapi.cn/",
            "https://acmetools.blob.core.chinacloudapi.cn",
            "acmetools.blob.core.chinacloudapi.cn",
        ),
        (
            "https://Blobs.acme.dev:8443",
            "https://blobs.acme.dev:8443",
            "blobs.acme.dev:8443",
        ),
        (
            "http://127.0.0.1:10000/devstoreaccount1",
            "http://127.0.0.1:10000/devstoreaccount1",
            "127.0.0.1:10000",
        ),
        ("http://[::1]:10000", "http://[::1]:10000", "[::1]:10000"),
        // The account's own hosts: the default one, the read-only one in its
        // second region, and one that is not a public name.
        (HOST, HOST, "acmetools.blob.core.windows.net"),
        (
            "https://acmetools-secondary.blob.core.windows.net",
            "https://acmetools-secondary.blob.core.windows.net",
            "acmetools-secondary.blob.core.windows.net",
        ),
        (
            "https://acmetools.privatelink.blob.core.windows.net",
            "https://acmetools.privatelink.blob.core.windows.net",
            "acmetools.privatelink.blob.core.windows.net",
        ),
    ] {
        assert_eq!(
            url(&[("uri", uri("a b")), ("endpoint", s(endpoint))]),
            Ok(format!("{base}/releases/a%20b"))
        );
        assert_eq!(auth(Some(endpoint)), Ok(json!([host])), "{endpoint}");
    }
    assert_eq!(auth(None), Ok(json!(["acmetools.blob.core.windows.net"])));

    for (endpoint, says) in [
        ("", "`endpoint`"),
        ("blobs.acme.dev", "is not a URL"),
        ("http://blobs.acme.dev", "use https"),
        ("https://u:SECRET@blobs.acme.dev", "username or password"),
        ("https://blobs.acme.dev?sig=SECRET", "a query or a fragment"),
        ("https://blobs.acme.dev#SECRET", "a query or a fragment"),
        // Another account than the one in `uri` or `account`.
        (
            "https://acmedata.blob.core.windows.net",
            "the address of the account acmedata, but",
        ),
        (
            "https://AcmeData.blob.core.windows.net.:8443/x",
            "names the account acmetools",
        ),
        (
            "https://acmedata-secondary.blob.core.windows.net",
            "the address of the account acmedata, but",
        ),
    ] {
        let blob = url(&[("uri", uri("tool")), ("endpoint", s(endpoint))]);
        for e in [
            blob.expect_err(endpoint),
            auth(Some(endpoint)).expect_err(endpoint),
        ] {
            assert!(e.contains(says), "{endpoint}: {e}");
            assert!(!e.contains("SECRET"), "{endpoint}: {e}");
        }
    }
}

/// The account becomes a host that the token is sent to, so it is a name and
/// nothing else.
#[test]
fn blob_auth_takes_an_account_name_alone() {
    for account in ACCOUNTS {
        let v = call_with(&auth_def("azure"), vec![s(account)], &[]).expect(account);
        assert_eq!(
            canonical(&v)["helper"]["hosts"],
            json!([format!("{account}.blob.core.windows.net")])
        );
    }
    for account in [
        "",
        "ab",
        "abcdefghijklmnopqrstuvwxy",
        "AcmeTools",
        "acme-tools",
        "acmetools.blob.core.windows.net",
        "https://acmetools",
        "evil.com/",
        "evil.com#",
        "*",
    ] {
        let e = call_with(&auth_def("azure"), vec![s(account)], &[]).expect_err(account);
        let e = format!("{e:#}");
        assert!(
            e.contains("heph.azure.blob_auth") && e.contains("`account`"),
            "{account}: {e}"
        );
    }
}

/// The whole config is compared, because every key in it is hashed. An extra
/// key would move the key of every blob already cached.
#[test]
fn blob_declares_the_fetch_and_the_extract() {
    let uri = (
        "uri",
        s("az://releases@acmetools.blob.core.windows.net/a/100% tool.tar.gz"),
    );
    let out = declare(&[
        uri.clone(),
        ("credentials", Value::List(vec![s("//auth:blob")])),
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
            "url": format!("{HOST}/releases/a/100%25%20tool.tar.gz"),
            "headers": {"Accept-Encoding": "identity", "x-ms-version": "2023-11-03"},
            "credentials": ["//auth:blob"],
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

/// The Azure identity and the account of the machine do not change the
/// declaration.
#[test]
fn blob_is_pure() {
    const BAIT: &[(&str, &str)] = &[
        ("AZURE_STORAGE_ACCOUNT", "hephpurity"),
        ("AZURE_STORAGE_SAS_TOKEN", "sig=heph-purity"),
        ("AZURE_STORAGE_ENDPOINT", "http://127.0.0.1:1"),
    ];
    assert_pure_across_environments("blob::tests::blob_is_pure", BAIT, || {
        let uri = s("az://releases@acmetools.blob.core.windows.net/tool");
        let out = declare(&[("uri", uri)]).expect("declared");
        canonical(&Value::Map(out.targets()[0].config.clone()))
    });
}
