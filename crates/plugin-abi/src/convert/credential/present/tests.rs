//! Each call of a presenter, there and back, and the answers that are refused.

use super::super::super::testing::{refused, sent};
use super::super::tests::{SECRET, hides, material, same_material, strings};
use super::*;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::ListenerDecl;
use hplugin::credential::kit::{RenderCtx, render};
use serde_json::json;

const CREDENTIAL: &str = "//p/q:cred";

fn map<V: Clone>(entries: &[(&str, V)]) -> BTreeMap<String, V> {
    let entries = entries.iter().cloned();
    entries.map(|(k, v)| (k.to_owned(), v)).collect()
}

fn text_map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    let entries = entries.iter();
    entries
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn decl() -> PresenterDecl {
    PresenterDecl {
        responds: true,
        reads_request: true,
        credential_shims: strings(&["each"]),
        listener: Some(ListenerDecl {
            body: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The two templates with the text `T` are one, and `$${` begins none.
const T: &str = "a ${read://o:v}${read://p/q:w} $${b} ${token}";

/// The second reference of [`T`], and nothing else.
const W: &str = "${read://p/q:w}";

fn present_request() -> PresentRequest {
    PresentRequest {
        credential: CREDENTIAL.to_owned(),
        package: "p/q".to_owned(),
        material: material(),
        config: json!({"z": T, "a": [T, W, "$${read://o:v}", 3, null]}),
        deferred: text_map(&[
            ("//o:v", SECRET),
            // A value that looks like a reference is never read again.
            ("//p/q:w", "${read://o:v}"),
            ("//not:used", "x"),
        ]),
        dir: "/d".into(),
        files: map(&[("key", PathBuf::from("/d/key"))]),
        helper: Some(HelperCall {
            command: "/bin/heph".into(),
            args: strings(&["auth", "helper", ""]),
        }),
        listener: Some(ListenerHandle {
            address: "127.0.0.1:65535".to_owned(),
            secret: SECRET.to_owned(),
        }),
        credential_shims: BTreeMap::new(),
    }
}

fn sections() -> Vec<ConfigSection> {
    let entry = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    vec![
        ConfigSection {
            claims: strings(&["b", "a"]),
            entries: vec![entry("z", SECRET), entry("a", ""), entry("z", "1")],
        },
        ConfigSection {
            claims: vec![],
            entries: vec![],
        },
    ]
}

/// `v` after a round trip through heph's own JSON.
fn today<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> serde_json::Value {
    let back: T = serde_json::from_value(serde_json::to_value(v).expect("json")).expect("json");
    serde_json::to_value(&back).expect("json")
}

fn as_json(v: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(v).expect("json")
}

#[test]
fn requires_crosses() {
    let config = present_request().config;
    let m = sent(&accepts_request_to_pb(&config).expect("out"));
    assert_eq!(accepts_request_from_pb(m).expect("back"), config);

    let fields = vec![AcceptedField {
        name: "token".to_owned(),
        spellings: strings(&["token"]),
        required: false,
        hint: None,
    }];
    let m = sent(&accepts_reply_to_pb(fields.clone()).expect("out"));
    assert_eq!(accepts_reply_from_pb(m).expect("back"), fields);
}

#[test]
fn check_crosses() {
    let req = CheckRequest {
        credential: CREDENTIAL.to_owned(),
        config: present_request().config,
        env: text_map(&[("B", T), ("A", "${token}"), ("E", "")]),
        files: text_map(&[("f", "x${file:key}")]),
    };
    let m = sent(&check_request_to_pb(&req).expect("out"));
    let back = check_request_from_pb(m).expect("back");
    assert_eq!(as_json(&back), today(&req));

    let edited = |edit: fn(&mut pb::CheckRequest)| {
        let mut m = check_request_to_pb(&req).expect("out");
        edit(&mut m);
        check_request_from_pb(m)
    };
    refused(
        edited(|m| {
            let null = value_to_pb(&Value::Null(), SPLIT).expect("out");
            m.files.insert("f".to_owned(), null);
        }),
        "CheckRequest.files[\"f\"]: it is neither a text nor a template",
    );
    refused(
        edited(|m| m.credential = None.into()),
        "CheckRequest.credential is missing",
    );

    let claims = vec![Claim {
        key: "k".to_owned(),
        label: String::new(),
        clash: "c".to_owned(),
    }];
    let m = sent(&check_reply_to_pb(claims.clone()));
    assert_eq!(check_reply_from_pb(m).expect("back"), claims);
}

/// The test compares what crosses with heph's own [`PresentRequest`]. The message
/// leaves out the package and the values by address on purpose. A template has
/// its values instead, and they give the text that `kit::render` gives.
#[test]
fn present_crosses() {
    let req = present_request();
    let m = present_request_to_pb(Present::of(req.clone(), &decl()).expect("of")).expect("out");
    let m = sent(&m);
    hides(&m);
    let texts: Vec<_> = m.templates.iter().map(|t| t.text.as_deref()).collect();
    assert_eq!(texts, [Some(W), Some(T)], "once, by the text");

    let back = present_request_from_pb(m).expect("back");
    assert_eq!(back.credential.format(), req.credential);
    same_material(&back.material, &req.material);
    let config = json_of_value(back.config.clone()).expect("json");
    assert_eq!(config.to_string(), req.config.to_string());
    assert_eq!((&back.dir, &back.files), (&req.dir, &req.files));
    assert_eq!(back.helper, req.helper);
    assert_eq!(back.listener, req.listener);
    hides(&back.listener);
    hides(&back.templates);
    assert_eq!(
        back.credential_shims,
        map(&[("each", credential_shim("each", CREDENTIAL))])
    );

    // The presenter itself reads `${token}` and `$$`. `W` has neither, so the
    // whole text of `render` can be compared.
    let package = PkgBuf::from("p/q");
    let ctx = RenderCtx {
        material: &req.material,
        helper: None,
        deferred: &req.deferred,
        pkg: &package,
    };
    let new = back.templates.iter().find(|t| t.text == W);
    assert_eq!(
        new.expect("there").value(),
        render(W, &ctx, &req.files).expect("render")
    );

    // The author reads a `PresentRequest`. It lacks the values that nothing
    // refers to, and the names of the credential's own executables are heph's.
    let read = back.into_request().expect("a request");
    let mut asked = req;
    asked.deferred.remove("//not:used");
    assert_eq!(today(&read), today(&asked));
    let made = credential_shim("each", CREDENTIAL);
    assert_eq!(read.credential_shims, map(&[("each", made.clone())]));
    assert_eq!(read.credential_shim("each"), made);
}

/// A presenter takes the name from the request, whatever its own library
/// would make of it.
#[test]
fn a_credentials_own_executable_has_the_name_that_heph_gave_it() {
    let p = Present::of(present_request(), &decl()).expect("of");
    let mut m = present_request_to_pb(p).expect("out");
    m.credential_shims = text_map(&[("each", "each-of-a-later-heph")]);
    let back = present_request_from_pb(sent(&m)).expect("back");
    let names = back.credential_shims.clone();
    let read = back.into_request().expect("a request");
    let shim = read.credential_shim("each");
    assert_eq!(shim, "each-of-a-later-heph");
    let rendered = Rendered {
        shims: vec![shim],
        ..Rendered::default()
    };
    let reply = present_reply_to_pb(rendered, &names).expect("out");
    assert_eq!(reply.shims, ["each"]);
}

/// What a presentation may lack.
#[test]
fn a_sparse_presentation_crosses() {
    let req = PresentRequest {
        config: json!(null),
        helper: None,
        listener: None,
        files: BTreeMap::new(),
        ..present_request()
    };
    let p = Present::of(req, &PresenterDecl::default()).expect("of");
    let m = sent(&present_request_to_pb(p).expect("out"));
    assert!(m.helper.is_unset() && m.listener.is_unset());
    let back = present_request_from_pb(m).expect("back");
    assert!(back.helper.is_none() && back.listener.is_none());
    assert!(back.templates.is_empty() && back.credential_shims.is_empty());
}

#[test]
fn a_presentation_heph_cannot_make_is_refused() {
    let of = |edit: fn(&mut PresentRequest)| {
        let mut req = present_request();
        edit(&mut req);
        Present::of(req, &decl())
    };
    refused(
        of(|r| r.package = "p".to_owned()),
        "the package of //p/q:cred is said to be \"p\"",
    );
    refused(
        of(|r| drop(r.deferred.remove("//p/q:w"))),
        "`${read://p/q:w}` has no value",
    );
    refused(
        of(|r| r.config = json!("${resource:cpu}")),
        "a presentation can't have `${resource:cpu}`",
    );
    for (address, says) in [
        ("127.0.0.1:0", "Loopback.port is 0"),
        ("127.0.0.1", "invalid socket address syntax"),
        (
            "127.0.0.10:1",
            "Loopback.ip is 127.0.0.10, and it is 127.0.0.1",
        ),
        ("127.0.0.1:65536", "invalid socket address syntax"),
        ("[::1]:80", "Loopback.ip is ::1, and it is 127.0.0.1"),
    ] {
        let mut req = present_request();
        req.listener.as_mut().expect("there").address = address.to_owned();
        let p = Present::of(req, &decl()).expect("of");
        refused(
            present_request_to_pb(p),
            &format!("PresentRequest.listener: it listens at {address:?}: {says}"),
        );
    }
}

#[test]
fn a_presentation_that_lacks_something_is_refused() {
    let edited = |edit: &dyn Fn(&mut pb::PresentRequest)| {
        let p = Present::of(present_request(), &decl()).expect("of");
        let mut m = present_request_to_pb(p).expect("out");
        edit(&mut m);
        present_request_from_pb(m)
    };
    refused(
        edited(&|m| m.credential = None.into()),
        "PresentRequest.credential is missing",
    );
    refused(
        edited(&|m| m.material = None.into()),
        "PresentRequest.material is missing",
    );
    refused(edited(&|m| m.dir = None), "PresentRequest.dir is missing");
    let loopback = |ip: Option<&str>, port| pb::Loopback {
        ip: ip.map(str::to_owned),
        port,
        ..Default::default()
    };
    for (address, says) in [
        (loopback(None, Some(1)), "Loopback.ip is missing"),
        (
            loopback(Some("0.0.0.0"), Some(1)),
            "Loopback.ip is \"0.0.0.0\", and it is 127.0.0.1",
        ),
        (
            loopback(Some("127.0.0.1"), None),
            "Loopback.port is missing",
        ),
        (
            loopback(Some("127.0.0.1"), Some(0)),
            "Loopback.port is 0, and it is from 1 to 65535",
        ),
        (
            loopback(Some("127.0.0.1"), Some(65536)),
            "Loopback.port is 65536, and it is from 1 to 65535",
        ),
    ] {
        refused(
            edited(&|m| {
                let listener = m.listener.as_option_mut().expect("there");
                listener.address = address.clone().into();
            }),
            &format!("PresentRequest.listener: ListenerHandle.address: {says}"),
        );
    }
}

/// A template without its values, or with other ones, would be rendered
/// wrong. The errors quote the templates, which are no secrets.
#[test]
fn values_that_are_not_the_templates_are_refused() {
    use pb::resolved_part::Part as Pb;
    let edited = |edit: fn(&mut Vec<pb::ResolvedTemplate>)| {
        let p = Present::of(present_request(), &decl()).expect("of");
        let mut m = present_request_to_pb(p).expect("out");
        edit(&mut m.templates);
        present_request_from_pb(m)
    };
    refused(
        edited(|t| drop(t.pop())),
        &format!("PresentRequest.templates: {T:?} is missing"),
    );
    refused(
        edited(|t| t.push(t[0].clone())),
        "PresentRequest.templates: \"${read://p/q:w}\" is there twice, or is in no config",
    );
    let not_those =
        format!("PresentRequest.templates: the parts of {T:?} are not those of the template");
    refused(edited(|t| drop(t[1].parts.pop())), &not_those);
    refused(edited(|t| t[1].parts.swap(1, 2)), &not_those);
    // The text is right, and a reference is said to be text.
    refused(
        edited(|t| t[1].parts[1].part = Some(Pb::Text("${read://o:v}".to_owned()))),
        &not_those,
    );
    refused(
        edited(|t| t[1].parts[0].part = None),
        "PresentRequest.templates[1]: ResolvedTemplate.parts[0]: ResolvedPart.part is missing",
    );

    // Texts may be cut anywhere, as those of a template.
    let cut = edited(|t| {
        let cut = ["a", "", " "].map(|s| pb::ResolvedPart {
            part: Some(Pb::Text(s.to_owned())),
            ..Default::default()
        });
        t[1].parts.splice(0..1, cut);
    })
    .expect("back");
    let whole = edited(|_| {}).expect("back");
    assert_eq!(cut.templates[1].value(), whole.templates[1].value());
}

/// The executables are named as declared, whatever heph made of the names.
#[test]
fn what_was_rendered_crosses() {
    let shims = map(&[("each", credential_shim("each", CREDENTIAL))]);
    let made = shims["each"].clone();
    let rendered = Rendered {
        env: text_map(&[("TOKEN", SECRET), ("EMPTY", "")]),
        files: map(&[("f", SECRET.as_bytes().to_vec()), ("b", vec![0xff])]),
        shims: vec!["plain".to_owned(), made.clone()],
        sections: sections(),
        netrc_file: Some("f".to_owned()),
    };
    for rendered in [rendered, Rendered::default()] {
        hides(&rendered);
        let m = present_reply_to_pb(rendered.clone(), &shims).expect("out");
        let m = sent(&m);
        hides(&m);
        assert!(m.shims.is_empty() || m.shims == ["plain", "each"]);
        let back = present_reply_from_pb(m, &shims).expect("back");
        assert_eq!(back, rendered);
        assert_eq!(as_json(&back), today(&rendered));
    }

    let named = |shim: &str| Rendered {
        shims: strings(&[shim]),
        ..Default::default()
    };
    refused(
        present_reply_to_pb(named("each"), &shims),
        &format!(
            "PresentReply.shims[0]: \"each\" is declared once per credential, and this \
             credential's is {made:?}"
        ),
    );
    let mut m = present_reply_to_pb(named("plain"), &shims).expect("out");
    m.shims = vec![made.clone()];
    refused(
        present_reply_from_pb(m, &shims),
        &format!(
            "PresentReply.shims[0]: {made:?} is what heph made of the name \"each\", which goes \
             here"
        ),
    );
}

#[test]
fn a_section_that_lacks_something_is_refused() {
    let edited = |edit: fn(&mut pb::ConfigEntry)| {
        let mut sections = sections();
        let mut m = config_section_to_pb(sections.remove(0));
        edit(&mut m.entries[0]);
        config_section_from_pb(m)
    };
    refused(
        edited(|e| e.key = None),
        "ConfigSection.entries[0]: ConfigEntry.key is missing",
    );
    refused(
        edited(|e| e.value = None),
        "ConfigSection.entries[0]: z: ConfigEntry.value is missing",
    );
}

#[test]
fn merge_crosses() {
    let part = |credential: &str, sections| MergePart {
        credential: credential.to_owned(),
        sections,
    };
    let req = MergeRequest {
        dir: "/d".into(),
        parts: vec![part("//z:z", sections()), part("//a:a@k=v", vec![])],
    };
    let m = sent(&merge_request_to_pb(req.clone()).expect("out"));
    hides(&m);
    let back = merge_request_from_pb(m).expect("back");
    hides(&back);
    assert_eq!(as_json(&back), today(&req));

    let none = MergeRequest {
        parts: vec![],
        ..req
    };
    refused(merge_request_to_pb(none), NO_PARTS);
    refused(merge_request_from_pb(pb::MergeRequest::default()), NO_PARTS);

    let merged = Merged {
        files: map(&[("f", SECRET.as_bytes().to_vec())]),
        env: text_map(&[("TOKEN", SECRET)]),
    };
    let m = sent(&merge_reply_to_pb(merged.clone()));
    hides(&m);
    let back = merge_reply_from_pb(m);
    hides(&back);
    assert_eq!(back, merged);
}

/// heph's type allows a request without a config. The message refuses one on
/// purpose.
#[test]
fn respond_crosses() {
    let req = RespondRequest {
        operation: Some("store".to_owned()),
        stdin: format!("password={SECRET}\n"),
        material: material(),
        config: Some(present_request().config),
    };
    // The presenter reads what the tool sent, and it is there when empty.
    for stdin in [req.stdin.clone(), String::new()] {
        let req = RespondRequest {
            stdin,
            ..req.clone()
        };
        let m = sent(&respond_request_to_pb(req.clone(), &decl()).expect("out"));
        hides(&m);
        assert!(m.input.is_some());
        let back = respond_request_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(as_json(&back), today(&req));
    }

    // This presenter does not read what the tool sent.
    let deaf = PresenterDecl {
        reads_request: false,
        ..decl()
    };
    let empty = RespondRequest {
        operation: None,
        stdin: String::new(),
        ..req.clone()
    };
    let m = sent(&respond_request_to_pb(empty.clone(), &deaf).expect("out"));
    assert!(m.input.is_none());
    let back = respond_request_from_pb(m).expect("back");
    assert_eq!(as_json(&back), today(&empty));
    refused(
        respond_request_to_pb(req.clone(), &deaf),
        "there is a request on stdin, which the presenter does not read",
    );
    let no_config = RespondRequest {
        config: None,
        ..req
    };
    refused(
        respond_request_to_pb(no_config, &decl()),
        "RespondRequest.config is missing",
    );

    for output in [SECRET.as_bytes().to_vec(), vec![]] {
        let m = sent(&respond_reply_to_pb(output.clone()));
        hides(&m);
        assert_eq!(respond_reply_from_pb(m).expect("back"), output);
    }
    refused(
        respond_reply_from_pb(pb::RespondReply::default()),
        "RespondReply.output is missing",
    );
}

fn request() -> ServeRequest {
    ServeRequest {
        method: "POST".to_owned(),
        path: "/a%20b".to_owned(),
        query: Some(format!("t={SECRET}")),
        headers: text_map(&[("x-token", SECRET), ("accept", "a, b")]),
        body: SECRET.as_bytes().to_vec(),
        secret: SECRET.to_owned(),
        material: None,
        material_error: None,
        config: present_request().config,
    }
}

fn deaf_listener() -> PresenterDecl {
    PresenterDecl {
        listener: Some(ListenerDecl::default()),
        ..Default::default()
    }
}

#[test]
fn admit_crosses() {
    let bare = ServeRequest {
        query: None,
        headers: BTreeMap::new(),
        body: vec![],
        config: json!(null),
        ..request()
    };
    for (req, decl, body) in [
        (request(), decl(), true),
        (bare.clone(), decl(), true),
        (bare, deaf_listener(), false),
    ] {
        let m = sent(&admit_request_to_pb(req.clone(), &decl).expect("out"));
        hides(&m);
        let sent_body = &m.request.as_option().expect("there").body;
        assert_eq!(sent_body.is_some(), body);
        let back = admit_request_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(as_json(&back), today(&req));
    }
    refused(
        admit_request_to_pb(request(), &deaf_listener()),
        "there is a request body, which the presenter does not read",
    );
    for early in [
        ServeRequest {
            material: Some(material()),
            ..request()
        },
        ServeRequest {
            material_error: Some("no".to_owned()),
            ..request()
        },
    ] {
        refused(
            admit_request_to_pb(early, &decl()),
            "a request that is not admitted yet has material, or an error about it",
        );
    }

    let edited = |edit: fn(&mut pb::AdmitRequest)| {
        let mut m = admit_request_to_pb(request(), &decl()).expect("out");
        edit(&mut m);
        admit_request_from_pb(m)
    };
    refused(
        edited(|m| m.secret = None),
        "AdmitRequest.secret is missing",
    );
    refused(
        edited(|m| m.request = None.into()),
        "AdmitRequest.request is missing",
    );
    refused(
        edited(|m| m.request = Some(pb::HttpRequest::default()).into()),
        "AdmitRequest.request: HttpRequest.method is missing",
    );
}

fn response() -> ServeResponse {
    ServeResponse {
        status: 200,
        headers: vec![
            ("Z".to_owned(), SECRET.to_owned()),
            ("A".to_owned(), "1".to_owned()),
            ("Z".to_owned(), String::new()),
        ],
        body: SECRET.as_bytes().to_vec(),
    }
}

#[test]
fn a_verdict_crosses() {
    for verdict in [Admission::Admit, Admission::Refuse(response())] {
        let m = sent(&admit_reply_to_pb(verdict.clone()));
        hides(&m);
        let back = admit_reply_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(back, verdict);
    }
    refused(
        admit_reply_from_pb(pb::AdmitReply::default()),
        "AdmitReply.verdict is missing",
    );
}

#[test]
fn serve_crosses() {
    let with = |material, material_error: Option<&str>| ServeRequest {
        material,
        material_error: material_error.map(str::to_owned),
        ..request()
    };
    for req in [with(Some(material()), None), with(None, Some(""))] {
        let m = sent(&serve_request_to_pb(req.clone(), &decl()).expect("out"));
        hides(&m);
        let back = serve_request_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(as_json(&back), today(&req));
    }
    refused(
        serve_request_to_pb(with(None, None), &decl()),
        "an admitted request has no material and no error about it",
    );
    refused(
        serve_request_to_pb(with(Some(material()), Some("x")), &decl()),
        "an admitted request has material and an error about it",
    );
    let mut m = serve_request_to_pb(with(None, Some("x")), &decl()).expect("out");
    m.outcome = None;
    refused(serve_request_from_pb(m), "ServeRequest.outcome is missing");
}

#[test]
fn an_answer_crosses() {
    for answer in [response(), ServeResponse::default()] {
        let m = sent(&serve_reply_to_pb(answer.clone()));
        hides(&m);
        let sent_body = &m.response.as_option().expect("there").body;
        assert_eq!(sent_body.is_some(), !answer.body.is_empty());
        let back = serve_reply_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(back, answer);
    }
    let edited = |edit: fn(&mut pb::HttpResponse)| {
        let mut m = http_response_to_pb(response());
        edit(&mut m);
        serve_reply_from_pb(pb::ServeReply {
            response: m.into(),
            ..Default::default()
        })
    };
    refused(
        edited(|m| m.status = None),
        "ServeReply.response: HttpResponse.status is missing",
    );
    refused(
        edited(|m| m.status = Some(65536)),
        "ServeReply.response: HttpResponse.status is 65536, which is no status",
    );
    refused(
        edited(|m| m.headers[1].value = None),
        "ServeReply.response: HttpResponse.headers[1]: A: HttpResponse.Header.value is missing",
    );
}
