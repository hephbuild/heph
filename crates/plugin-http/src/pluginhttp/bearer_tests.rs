use super::super::DRIVER_NAME;
use super::*;
use hplugin::credential::Material;
use hplugin::credential::declare::testing::{call_with, canonical};
use hplugin::credential::kit::testing::{
    PresenterNow, assert_helper_fields_decode, check, material, present_req,
};
use hplugin::credential::kit::{HttpHelperAnswer, parse_http_helper_answer};
use serde_json::json;

const SECRET: &str = "SECRET-token";

/// The presenter's answer to a request for `uri`, when the credential covers
/// `hosts`.
fn ask(hosts: &[&str], uri: &str, m: Material) -> anyhow::Result<String> {
    let req = RespondRequest {
        operation: None,
        stdin: HttpHelperRequest::new(uri).encode()?,
        material: m,
        config: Some(json!({ "hosts": hosts })),
    };
    respond(&req)
}

/// The headers that the presenter answers `req` with. A refusal is an error with
/// its reason.
fn respond(req: &RespondRequest) -> anyhow::Result<String> {
    let answer = PresenterNow::respond(&Bearer, req)?;
    let headers = match parse_http_helper_answer(&answer)? {
        HttpHelperAnswer::Headers(headers) => headers,
        HttpHelperAnswer::Refused(reason) => anyhow::bail!("refused: {reason}"),
    };
    // Return every header, so a test sees one that it does not expect.
    let shown = headers.iter().map(|(k, v)| format!("{k}: {}", v.join(",")));
    Ok(shown.collect::<Vec<_>>().join("\n"))
}

fn token(value: &str) -> Material {
    material(&[("token", value)], None)
}

/// A host matches exactly, but its case does not matter. An entry with a port
/// covers only that port. An entry without one covers only the default port of
/// the URL's scheme.
#[test]
fn bearer_host_matching() {
    for (entry, uri, covered) in [
        ("storage.example", "https://storage.example/a?b", true),
        // The case differs in the entry or in the URL.
        ("Storage.Example", "https://storage.example/", true),
        ("storage.example", "https://STORAGE.example/", true),
        // Similar names that are other hosts.
        ("storage.example", "https://evil-storage.example/", false),
        ("storage.example", "https://a.storage.example/", false),
        ("a.storage.example", "https://storage.example/", false),
        (
            "storage.example",
            "https://storage.example.evil.com/",
            false,
        ),
        (
            "storage.example",
            "https://evil.com\\@storage.example/",
            false,
        ),
        // With a final dot it is another name for the resolver and for the
        // certificate check.
        ("storage.example", "https://storage.example./", false),
        ("storage.example.", "https://storage.example/", false),
        // Ports.
        ("storage.example", "https://storage.example:443/", true),
        ("storage.example:443", "https://storage.example/", true),
        ("storage.example:443", "https://storage.example:443/", true),
        ("storage.example", "https://storage.example:8443/", false),
        (
            "storage.example:8443",
            "https://storage.example:8443/",
            true,
        ),
        ("storage.example:8443", "https://storage.example/", false),
        (
            "storage.example:443",
            "https://storage.example:8443/",
            false,
        ),
        ("storage.example:80", "https://storage.example/", false),
        // The colons of an IPv6 address start no port. Two spellings of one
        // address match.
        ("[2001:db8::1]", "https://[2001:db8::1]/", true),
        ("[2001:db8::1]", "https://[2001:DB8:0::1]/", true),
        ("[2001:db8::1]", "https://[2001:db8::2]/", false),
        ("[2001:db8::1]:8443", "https://[2001:db8::1]:8443/", true),
        ("[2001:db8::1]:8443", "https://[2001:db8::1]/", false),
        // An international name and its ASCII form are one host.
        ("bücher.example", "https://xn--bcher-kva.example/", true),
        // A loopback host may use http, whose default port is 80.
        ("localhost", "http://localhost/", true),
        ("localhost", "http://localhost:8080/", false),
        ("localhost:443", "http://localhost/", false),
        ("127.0.0.1:8080", "http://127.0.0.1:8080/", true),
        ("[::1]:8080", "http://[::1]:8080/", true),
    ] {
        let got = ask(&[entry], uri, token(SECRET));
        assert_eq!(got.is_ok(), covered, "{entry} for {uri}: {got:?}");
    }

    let two = ["one.example", "two.example:8443"];
    ask(&two, "https://two.example:8443/", token(SECRET)).expect("the second entry");

    // Both the presenter's check and the function refuse these entries. Neither
    // may quote a part that can be a password.
    let def = functions(DRIVER_NAME).remove(0);
    for (entry, says) in [
        ("", "is empty"),
        (" ", "is empty"),
        ("*", "wildcard"),
        ("*.storage.example", "wildcard"),
        ("https://storage.example", "more than a host"),
        ("https://u:SECRET@storage.example", "more than a host"),
        ("u:SECRET@storage.example", "more than a host"),
        ("storage.example/SECRET", "more than a host"),
        ("storage.example?k=SECRET", "more than a host"),
        ("storage.example#SECRET", "more than a host"),
        ("storage%2eexample", "more than a host"),
        ("//storage.example", "more than a host"),
        ("storage.example:", "no valid port"),
        ("storage.example:0", "no valid port"),
        ("storage.example:+443", "no valid port"),
        ("storage.example:65536", "no valid port"),
        ("storage.example:https", "no valid port"),
        (":443", "is not a host"),
        ("::1", "in brackets"),
        ("2001:db8::1", "in brackets"),
        ("[::1", "in brackets"),
        ("a[::1]", "is not a host"),
        ("[::1]a", "is not a host"),
        ("storage.example evil.com", "is not a host"),
        ("storage.example\n", "is not a host"),
    ] {
        let hosts = json!(["fine.example", entry]);
        let checked = check(&Bearer, json!({ "hosts": hosts }), &[], &[]).expect_err(entry);
        let list = ["fine.example", entry].map(|h| Value::String(h.to_string()));
        let called = call_with(&def, vec![Value::List(list.to_vec())], &[]).expect_err(entry);
        for err in [checked, called] {
            let msg = format!("{err:#}");
            assert!(msg.contains(says), "{entry:?}: {msg}");
            assert!(msg.contains("`hosts` entry 2"), "{entry:?}: {msg}");
            assert!(!msg.contains("SECRET"), "{entry:?}: {msg}");
        }
    }
    for config in [
        json!({"hosts": []}),
        json!({}),
        json!({"hosts": ["${read://p:h}"]}),
    ] {
        check(&Bearer, config.clone(), &[], &[]).expect_err(&config.to_string());
    }
}

/// The error names the hosts that the credential covers and the requested host.
/// It never quotes the query of the URL, which may be a secret.
#[test]
fn bearer_refuses_a_host_it_does_not_list() {
    let hosts = ["one.example", "two.example:8443"];
    let refused = |uri: &str| {
        let err = ask(&hosts, uri, token(SECRET)).expect_err(uri);
        let msg = format!("{err:#}");
        assert!(!msg.contains("SECRET"), "{uri}: {msg}");
        assert!(msg.starts_with("refused: "), "{uri}: {msg}");
        msg
    };
    let msg = refused("https://other.example:9443/a?sig=SECRET#SECRET");
    assert!(msg.contains("one.example, two.example:8443"), "{msg}");
    assert!(msg.contains("other.example:9443"), "{msg}");

    // A listed host is refused over `http`, and so is a URL with a username.
    let msg = refused("http://one.example/?sig=SECRET");
    assert!(msg.contains("clear text"), "{msg}");
    let msg = refused("https://one.example:SECRET@evil.com/");
    assert!(msg.contains("username or password"), "{msg}");
    refused("one.example/a?sig=SECRET");
    refused("file:///a?sig=SECRET");
}

/// Without its hosts, the presenter cannot know whether a URL may get the token,
/// so it must not answer.
#[test]
fn bearer_answers_nothing_without_its_hosts() {
    let mut req = RespondRequest::new(r#"{"uri":"https://one.example/"}"#, token(SECRET));
    let err = respond(&req).expect_err("no config");
    assert!(!format!("{err:#}").contains(SECRET));
    req.config = Some(json!({"hosts": ["one.example"]}));
    respond(&req).expect("with them");
    req.stdin = "SECRET".to_string();
    let err = respond(&req).expect_err("no request");
    assert!(!format!("{err:#}").contains("SECRET"), "{err:#}");
}

#[test]
fn bearer_sends_the_token_and_refuses_one_no_header_can_hold() {
    let ask = |m| ask(&["one.example"], "https://one.example/", m);
    assert_eq!(
        ask(token("a.b-c_~+/==")).expect("answer"),
        "Authorization: Bearer a.b-c_~+/=="
    );
    for bad in [
        "",
        "SECRET\n",
        "SECRET\r\nX: y",
        "SEC RET",
        "SECRET\0",
        "SECRETé",
    ] {
        let msg = format!("{:#}", ask(token(bad)).expect_err(bad));
        assert!(msg.contains("cannot be sent in a header"), "{msg}");
        assert!(!msg.contains("SEC"), "{msg}");
    }
    // Only the field `token` is a bearer token.
    let other = material(&[("password", SECRET)], None);
    let msg = format!("{:#}", ask(other).expect_err("no token"));
    assert!(
        msg.contains("no bearer token") && msg.contains("a field named `token`;"),
        "{msg}"
    );
    assert!(!msg.contains(SECRET), "{msg}");
}

#[test]
fn bearer_renders_nothing() {
    let config = json!({"hosts": ["one.example"]});
    let req = present_req("//auth:c", config, &token(SECRET));
    let out = PresenterNow::present(&Bearer, &req).expect("present");
    assert!(
        out == Rendered::default() && CredentialPresenter::declaration(&Bearer).renders_nothing()
    );
}

#[test]
fn the_function_names_the_presenter() {
    assert_helper_fields_decode::<BearerConfig>(&bearer_helper_fields());
    let def = functions(DRIVER_NAME).remove(0);
    let one = Value::String("one.example".to_string());
    for hosts in [one.clone(), Value::List(vec![one])] {
        let v = call_with(&def, vec![hosts], &[]).expect("heph.http_fetch.bearer");
        assert_eq!(
            canonical(&v),
            json!({"helper": {"presenter": "http_fetch.bearer", "hosts": ["one.example"]}})
        );
    }
    call_with(&def, vec![], &[]).expect_err("hosts is required");
    call_with(&def, vec![Value::List(vec![])], &[]).expect_err("hosts is empty");
}
