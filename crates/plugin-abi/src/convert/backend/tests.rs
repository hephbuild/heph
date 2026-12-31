//! What a cache backend says and is asked comes back as it was sent, and what breaks a rule of the
//! schema is refused.

use super::super::testing::{refused, sent};
use super::*;
use crate::convert::diag::errors::failed_call;
use crate::protocol::features;
use hplugin::diagnostic::{Diagnostic, Stage, find_diagnostic};
use hplugin::error::{CancelledError, is_cancelled};

/// What stands where a user may write a password.
const SECRET: &str = "hunter2";

fn on() -> Features {
    Features::new(features::ALL, |_| None)
}

fn from(features: &Features) -> From<'_> {
    From {
        features,
        failed: &|why| failed_call(why, Stage::Run, "store", None),
    }
}

fn decl() -> BackendDecl {
    BackendDecl {
        schemes: vec!["st".to_owned(), "sta".to_owned()],
        accepts: vec!["token".to_owned(), "key".to_owned()],
        env_namespace: String::new(),
        kind_label: "store".to_owned(),
        https_hosts: vec![HttpsHost {
            suffix: "store.example".to_owned(),
            rewrites: vec![
                HostRewrite {
                    host: "{bucket}.store.**".to_owned(),
                    uri: "st://{bucket}/{path}".to_owned(),
                    options: BTreeMap::from([("region".to_owned(), "{first}".to_owned())]),
                },
                HostRewrite::default(),
            ],
        }],
    }
}

fn open() -> OpenRequest {
    OpenRequest {
        uri: format!("ST://user:{SECRET}@bucket/p"),
        concurrency: 32,
        options: BTreeMap::from([("endpoint".to_owned(), format!("https://u:{SECRET}@e"))]),
        cache_env_prefix: "HEPH_CACHE_MAIN_".to_owned(),
        env: vec![
            ("A".to_owned(), String::new()),
            ("KEY".to_owned(), SECRET.to_owned()),
        ],
        credentialed: true,
    }
}

fn chain(e: &anyhow::Error) -> Vec<String> {
    e.chain().map(ToString::to_string).collect()
}

/// `v` after a round trip through the JSON of heph's own type.
fn today<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> T {
    serde_json::from_slice(&serde_json::to_vec(v).expect("writes")).expect("reads")
}

// ---- The declaration ----

#[test]
fn a_declaration_comes_back_as_today() {
    for d in [
        decl(),
        BackendDecl {
            kind_label: "x".to_owned(),
            ..Default::default()
        },
    ] {
        let back = backend_decl_from_pb(sent(&backend_decl_to_pb(&d))).expect("reads");
        assert_eq!(back, d);
        assert_eq!(back, today(&d));
    }
}

/// heph's type has the namespace, but no message has it, because nothing in heph
/// reads it.
#[test]
fn the_environment_namespace_stays_behind() {
    let named = BackendDecl {
        env_namespace: "HEPH_STORE_".to_owned(),
        ..decl()
    };
    let back = backend_decl_from_pb(sent(&backend_decl_to_pb(&named))).expect("reads");
    assert_eq!(back, decl());
}

#[test]
fn a_declaration_says_what_the_schema_requires() {
    let mut d = backend_decl_to_pb(&decl());
    d.kind_label = Some(String::new());
    refused(backend_decl_from_pb(d), "BackendDecl.kind_label is empty");

    let mut d = backend_decl_to_pb(&decl());
    d.https_hosts[0].rewrites[1].uri = None;
    refused(
        backend_decl_from_pb(d),
        "BackendDecl.https_hosts[0]: HttpsHost.rewrites[1]: HostRewrite.uri is missing",
    );
    let mut d = backend_decl_to_pb(&decl());
    d.https_hosts[0].suffix = None;
    refused(
        backend_decl_from_pb(d),
        "BackendDecl.https_hosts[0]: HttpsHost.suffix is missing",
    );
}

// ---- Opening ----

#[test]
fn a_cache_to_open_comes_back_as_today() {
    for request in [
        open(),
        OpenRequest {
            uri: "st://b".to_owned(),
            concurrency: 1,
            ..Default::default()
        },
    ] {
        let (cx, back) = open_from_pb(sent(&open_to_pb(7, request.clone()))).expect("reads");
        assert_eq!(cx, 7);
        assert!(back == request, "{back:?}");
        assert!(back == today(&request), "{back:?}");
    }
}

/// The message is stricter than heph's type on purpose: `env` is a map in it, and
/// the number of requests is at least 1.
#[test]
fn a_variable_is_there_once_and_there_is_at_least_one_request() {
    let var = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let request = OpenRequest {
        concurrency: 0,
        env: vec![var("B", "first"), var("A", ""), var("B", "second")],
        ..open()
    };
    let (_, back) = open_from_pb(sent(&open_to_pb(1, request))).expect("reads");
    assert_eq!(back.env, [var("A", ""), var("B", "first")]);
    assert_eq!(back.concurrency, 1);
}

#[test]
fn an_open_says_what_the_schema_requires() {
    type Change = fn(&mut pb::BackendOpenRequest);
    let cases: [(Change, &str); 6] = [
        (|r| r.cx = None, "cx is missing"),
        (|r| r.uri = None, "uri is missing"),
        (|r| r.concurrency = None, "concurrency is missing"),
        (
            |r| r.concurrency = Some(0),
            "concurrency is 0, and it is at least 1",
        ),
        (|r| r.cache_env_prefix = None, "cache_env_prefix is missing"),
        (|r| r.credentialed = None, "credentialed is missing"),
    ];
    for (change, says) in cases {
        let mut r = open_to_pb(1, open());
        change(&mut r);
        let got = open_from_pb(r);
        let e = got.expect_err(says);
        assert_eq!(format!("{e:#}"), format!("BackendOpenRequest.{says}"));
        // Neither the URI nor a value, however it is printed.
        assert!(!format!("{e:?}").contains(SECRET), "{says}");
    }
}

#[test]
fn no_debug_output_has_the_uri_or_a_value() {
    let message = open_to_pb(1, open());
    let (_, back) = open_from_pb(sent(&message)).expect("reads");
    let shown = [
        format!("{message:?}"),
        format!("{message:#?}"),
        format!("{:?}", open()),
        format!("{back:#?}"),
    ];
    for shown in shown {
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(shown.contains("endpoint"), "{shown}");
        assert!(shown.contains("KEY"), "{shown}");
    }
}

#[test]
fn an_opened_cache_is_its_number_and_its_remedy() {
    let f = on();
    // An empty one is not the same as none.
    for remedy in [None, Some(""), Some("cloud login\n--now")] {
        let remedy = remedy.map(str::to_owned);
        let opened = open_reply_to_pb(Ok((9, remedy.clone())), &f);
        let back = open_reply_from_pb(sent(&opened), from(&f)).expect("opened");
        assert_eq!(back, (9, remedy));
    }
    let refusal = open_reply_to_pb(Err(BackendFailure::auth(anyhow::anyhow!("no"))), &f);
    let e = open_reply_from_pb(sent(&refusal), from(&f)).expect_err("failed");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth);
}

// ---- The ends of an op ----

/// What `result` is, by its type.
#[derive(Debug, PartialEq)]
enum End<T> {
    Is(T),
    Failed(FailureKind),
}

fn end<T>(result: anyhow::Result<T>) -> End<T> {
    match result {
        Ok(is) => End::Is(is),
        Err(e) => End::Failed(BackendFailure::kind_of(&e)),
    }
}

fn failures() -> [(FailureKind, anyhow::Error); 3] {
    // Each text names another kind than the type does, because no code may read
    // the kind from the text.
    [
        (FailureKind::Other, anyhow::anyhow!("401 no such object")),
        (
            FailureKind::Auth,
            BackendFailure::auth(anyhow::anyhow!("connection reset")).context("get k"),
        ),
        (
            FailureKind::Skip,
            BackendFailure::skip(anyhow::anyhow!("authentication failed")),
        ),
    ]
}

/// For each op that reads: there, not there, unreachable, refused and skipped
/// are five different things.
#[test]
fn every_end_of_every_op_stays_apart_by_type() {
    let f = on();
    let get = |out| {
        end(get_to_file_reply_from_pb(
            sent(&get_to_file_reply_to_pb(out, &f)),
            from(&f),
        ))
    };
    let put = |out| {
        end(put_from_file_reply_from_pb(
            sent(&put_from_file_reply_to_pb(out, &f)),
            from(&f),
        ))
    };
    let read = |out| {
        end(read_small_reply_from_pb(
            sent(&read_small_reply_to_pb(out, &f)),
            from(&f),
        ))
    };
    let write = |out| {
        end(write_small_reply_from_pb(
            sent(&write_small_reply_to_pb(out, &f)),
            from(&f),
        ))
    };
    let exists = |out| {
        end(exists_reply_from_pb(
            sent(&exists_reply_to_pb(out, &f)),
            from(&f),
        ))
    };
    let list = |out| {
        end(list_names_reply_from_pb(
            sent(&list_names_reply_to_pb(out, &f)),
            from(&f),
        ))
    };

    assert_eq!(get(Ok(None)), End::Is(None));
    assert_eq!(get(Ok(Some(0))), End::Is(Some(0)));
    assert_eq!(get(Ok(Some(u64::MAX))), End::Is(Some(u64::MAX)));
    assert_eq!(put(Ok(())), End::Is(()));
    assert_eq!(read(Ok(None)), End::Is(None));
    // An empty object is there.
    assert_eq!(read(Ok(Some(vec![]))), End::Is(Some(vec![])));
    assert_eq!(read(Ok(Some(vec![0, 255]))), End::Is(Some(vec![0, 255])));
    assert_eq!(write(Ok(())), End::Is(()));
    assert_eq!(exists(Ok(true)), End::Is(true));
    assert_eq!(exists(Ok(false)), End::Is(false));
    assert_eq!(list(Ok(vec![])), End::Is(vec![]));
    let names = vec!["b".to_owned(), "a b".to_owned()];
    assert_eq!(list(Ok(names.clone())), End::Is(names));

    for i in 0..3 {
        let failure = || failures().into_iter().nth(i).expect("three");
        let (kind, _) = failure();
        assert_eq!(get(Err(failure().1)), End::Failed(kind));
        assert_eq!(put(Err(failure().1)), End::Failed(kind));
        assert_eq!(read(Err(failure().1)), End::Failed(kind));
        assert_eq!(write(Err(failure().1)), End::Failed(kind));
        assert_eq!(exists(Err(failure().1)), End::Failed(kind));
        assert_eq!(list(Err(failure().1)), End::Failed(kind));
    }
}

#[test]
fn a_reply_without_an_outcome_is_an_error() {
    let f = on();
    refused(
        open_reply_from_pb(Default::default(), from(&f)),
        "BackendOpenReply.outcome is missing",
    );
    refused(
        get_to_file_reply_from_pb(Default::default(), from(&f)),
        "GetToFileReply.outcome is missing",
    );
    refused(
        put_from_file_reply_from_pb(Default::default(), from(&f)),
        "PutFromFileReply.outcome is missing",
    );
    refused(
        read_small_reply_from_pb(Default::default(), from(&f)),
        "ReadSmallReply.outcome is missing",
    );
    refused(
        write_small_reply_from_pb(Default::default(), from(&f)),
        "WriteSmallReply.outcome is missing",
    );
    refused(
        exists_reply_from_pb(Default::default(), from(&f)),
        "ExistsReply.outcome is missing",
    );
    refused(
        list_names_reply_from_pb(Default::default(), from(&f)),
        "ListNamesReply.outcome is missing",
    );
    refused(
        material_reply_from_pb(Default::default(), &f),
        "MaterialReply.outcome is missing",
    );
    let unsaid = pb::GetToFileReply {
        outcome: Some(pb::get_to_file_reply::Written::default().into()),
        ..Default::default()
    };
    refused(
        get_to_file_reply_from_pb(unsaid, from(&f)),
        "GetToFileReply.Written.size is missing",
    );
    let unsaid = pb::ReadSmallReply {
        outcome: Some(pb::read_small_reply::Object::default().into()),
        ..Default::default()
    };
    refused(
        read_small_reply_from_pb(unsaid, from(&f)),
        "ReadSmallReply.Object.content is missing",
    );
}

// ---- Failures ----

/// The test compares every link of the chain. The first link is the type, and
/// what the backend said is under it. The backend's own type arrives as a text,
/// so its words are there twice.
#[test]
fn a_failure_reads_as_the_backend_said_it() {
    const AUTH: &str = "authentication failed";
    const SKIP: &str = "skipped by its credential";
    let reads: [(FailureKind, &[&str]); 3] = [
        (FailureKind::Other, &["401 no such object"]),
        (
            FailureKind::Auth,
            &[AUTH, "get k", AUTH, "connection reset"],
        ),
        (FailureKind::Skip, &[SKIP, SKIP, AUTH]),
    ];
    let f = on();
    for ((sent_as, e), (kind, says)) in failures().into_iter().zip(reads) {
        assert_eq!(sent_as, kind);
        let back = from(&f).failure(sent(&failure_to_pb(&e, &f)));
        assert_eq!(chain(&back), says);
        assert_eq!(BackendFailure::kind_of(&back), kind);
    }
}

#[test]
fn a_failure_keeps_its_types() {
    let f = on();
    let stopped = BackendFailure::auth(anyhow::Error::new(CancelledError));
    let back = from(&f).failure(sent(&failure_to_pb(&stopped, &f)));
    assert!(is_cancelled(&back), "{back:?}");
    // A backend can't blame another plugin.
    let mut d = Diagnostic::new(Stage::Parse, "bad bucket");
    d.plugin = Some("other".to_owned());
    let back = from(&f).failure(sent(&failure_to_pb(&anyhow::Error::new(d), &f)));
    let d = find_diagnostic(&back).expect("its diagnostic");
    assert_eq!((d.stage, d.plugin.as_deref()), (Stage::Run, Some("store")));
}

/// An incomplete failure is still a failure, and nothing that it says is lost.
#[test]
fn a_failure_that_says_too_little_keeps_what_it_says() {
    let f = on();
    let whole = || failure_to_pb(&BackendFailure::auth(anyhow::anyhow!("403")), &f);
    let text = |e: &anyhow::Error| format!("{e:#}");

    let mut wordless = whole();
    wordless.error = Default::default();
    let e = from(&f).failure(wordless);
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth);
    assert_eq!(
        text(&e),
        "authentication failed: BackendFailure.error is missing"
    );

    let cases = [
        (None, "is missing"),
        (
            Some(EnumValue::Known(pb::FailureKind::Unspecified)),
            "is missing",
        ),
        (
            Some(EnumValue::Unknown(9)),
            "has the value 9, which is unknown",
        ),
    ];
    for (kind, says) in cases {
        let mut unkind = whole();
        unkind.kind = kind;
        let e = from(&f).failure(unkind);
        assert_eq!(BackendFailure::kind_of(&e), FailureKind::Other);
        assert_eq!(
            text(&e),
            format!("BackendFailure.kind {says}: authentication failed: 403")
        );
    }
}

// ---- The material ----

#[test]
fn a_material_is_shown_by_no_debug_output() {
    let f = on();
    let material = pb::Material {
        fields: BTreeMap::from([("token".to_owned(), SECRET.to_owned())]),
        ..Default::default()
    };
    let reply = material_reply_to_pb(Ok(material.clone()), &f, None);
    assert!(!format!("{reply:?}").contains(SECRET), "{reply:?}");
    let back = material_reply_from_pb(sent(&reply), &f).expect("a material");
    assert_eq!(back, material);
}

/// The skip that heph decides on goes to the backend, through a library that
/// keeps no type of anyhow's, and back on the failure of the op.
#[test]
fn a_skip_comes_back_on_the_failure_of_the_op() {
    let f = on();
    let skip = BackendFailure::skip(anyhow::anyhow!("lapsed"));
    let got = material_reply_from_pb(sent(&material_reply_to_pb(Err(skip), &f, None)), &f)
        .expect_err("no material");
    assert_eq!(BackendFailure::kind_of(&got), FailureKind::Skip);
    let of_a_library: Box<dyn std::error::Error + Send + Sync> = got.into();
    let op = anyhow::Error::from_boxed(of_a_library).context("get k");
    let back = get_to_file_reply_from_pb(sent(&get_to_file_reply_to_pb(Err(op), &f)), from(&f))
        .expect_err("skipped");
    assert_eq!(BackendFailure::kind_of(&back), FailureKind::Skip);
}

/// As a diagnostic, it would come back to heph as if the backend had made it.
#[test]
fn a_diagnostic_of_heph_is_text_for_the_backend() {
    let f = on();
    let d = anyhow::Error::new(Diagnostic::new(Stage::Parse, "no such credential"));
    let e = material_reply_from_pb(sent(&material_reply_to_pb(Err(d), &f, None)), &f)
        .expect_err("no material");
    assert!(find_diagnostic(&e).is_none(), "{e:?}");
    assert!(format!("{e:#}").contains("no such credential"), "{e:#}");
}

// ---- Requests ----

#[test]
fn a_request_comes_back() {
    let (key, file) = ("a/b@1=,_-.x", Path::new("/tmp/x y/é"));
    let both = (key.to_owned(), file.to_path_buf());
    let r = get_to_file_to_pb(key, file).expect("writes");
    assert_eq!(get_to_file_from_pb(sent(&r)).expect("reads"), both);
    let r = put_from_file_to_pb(key, file).expect("writes");
    assert_eq!(put_from_file_from_pb(sent(&r)).expect("reads"), both);
    let r = read_small_to_pb(key).expect("writes");
    assert_eq!(read_small_from_pb(sent(&r)).expect("reads"), key);
    let r = exists_to_pb(key).expect("writes");
    assert_eq!(exists_from_pb(sent(&r)).expect("reads"), key);
    for content in [&b""[..], b"\0\xff"] {
        let r = write_small_to_pb(key, content).expect("writes");
        let back = write_small_from_pb(sent(&r)).expect("reads");
        assert_eq!(back, (key.to_owned(), content.to_vec()));
    }
    for prefix in ["a/b", "a/b/"] {
        let r = list_names_to_pb(prefix).expect("writes");
        assert_eq!(list_names_from_pb(sent(&r)).expect("reads"), prefix);
    }
}

/// A store of files makes a path of a key, so a bad key must not cross.
#[test]
fn what_is_no_key_is_refused_on_both_sides() {
    let long = "x".repeat(CACHE_KEY_PART_MAX_BYTES + 1);
    let bad = [
        "", "/a", "a/", "a//b", ".", "..", "a/../b", "a b", "a\\b", "a\0", "é", "a%2f", &long,
    ];
    for key in bad {
        let says = format!("ExistsRequest.key is {key:?}, which is no key of an object");
        refused(exists_to_pb(key), &says);
        let r = pb::ExistsRequest {
            key: Some(key.to_owned()),
            ..Default::default()
        };
        refused(exists_from_pb(r), &says);
    }
    exists_to_pb(&"x".repeat(CACHE_KEY_PART_MAX_BYTES)).expect("the longest part");
    exists_to_pb("...").expect("a name like any other");
    for prefix in ["", "/", "a//", "../a/"] {
        list_names_to_pb(prefix).expect_err(prefix);
        let r = pb::ListNamesRequest {
            prefix: Some(prefix.to_owned()),
            ..Default::default()
        };
        list_names_from_pb(r).expect_err(prefix);
    }
}

#[test]
fn a_file_is_absolute_and_utf_8() {
    use std::os::unix::ffi::OsStrExt as _;
    refused(
        get_to_file_to_pb("k", Path::new("x")),
        "GetToFileRequest.dest is x, which is not absolute",
    );
    let r = pb::PutFromFileRequest {
        key: Some("k".to_owned()),
        src: Some("x".to_owned()),
        ..Default::default()
    };
    refused(
        put_from_file_from_pb(r),
        "PutFromFileRequest.src is x, which is not absolute",
    );
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/\xff"));
    refused(
        put_from_file_to_pb("k", odd),
        "PutFromFileRequest.src is /\u{fffd}, which is not UTF-8",
    );
}

#[test]
fn a_request_says_what_the_schema_requires() {
    refused(
        get_to_file_from_pb(Default::default()),
        "GetToFileRequest.key is missing",
    );
    refused(
        put_from_file_from_pb(Default::default()),
        "PutFromFileRequest.key is missing",
    );
    refused(
        read_small_from_pb(Default::default()),
        "ReadSmallRequest.key is missing",
    );
    refused(
        exists_from_pb(Default::default()),
        "ExistsRequest.key is missing",
    );
    refused(
        list_names_from_pb(Default::default()),
        "ListNamesRequest.prefix is missing",
    );
    let r = pb::WriteSmallRequest {
        key: Some("k".to_owned()),
        ..Default::default()
    };
    refused(
        write_small_from_pb(r),
        "WriteSmallRequest.content is missing",
    );
}
