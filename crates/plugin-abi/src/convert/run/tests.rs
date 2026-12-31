//! A run, what crosses during it, and what it made or how it failed come back as they were sent, and
//! what breaks a rule is refused.

use super::super::credential::present::ResolvedPart;
use super::super::testing::{refused, sent};
use super::artifact::*;
use super::attached::*;
use super::*;
use crate::feature::Features;
use crate::limits::CREDENTIAL_OPERATION_MAX_BYTES;
use crate::protocol::pb::run_input::Entries;
use hcore::process::{Disposition, Signal};
use hplugin::driver::outputartifact::{
    Content, ContentFile, ContentPath, ContentRaw, OutputArtifact, Type,
};
use hplugin::driver::targetdef::{CacheConfig, Entrypoint, Workdir};
use hplugin::driver::{Foreground, InputHash, RunOptions, RunStdio, signal_channel};
use hplugin::error::ProcessFailed;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::sync::Arc;

fn addr() -> Addr {
    hmodel::htaddr::parse_addr("//a/b:c").expect("addr")
}

fn all() -> Features {
    Features::new(crate::protocol::features::ALL, |_| None)
}

fn def(offers_pty: Option<bool>) -> TargetDef {
    TargetDef {
        addr: addr(),
        cache: CacheConfig::off(),
        entrypoint: offers_pty.map(|pty| {
            let e = Entrypoint::new(true, Workdir::Caller);
            if pty { e.with_pty() } else { e }
        }),
        ..Default::default()
    }
}

fn staged() -> StagedInput {
    StagedInput {
        r#type: inputartifact::Type::Dep,
        origin_id: "dep|x|0".to_owned(),
        source_addr: addr(),
        filters: vec!["*.go".to_owned()],
        annotations: BTreeMap::from([("mine".to_owned(), "1".to_owned())]),
        unpack_dir: "/s/ws".into(),
        entries: StagedEntries::File("/s/entries/0".into()),
        hashout: Some("h".to_owned()),
    }
}

fn credential() -> Presented {
    Presented {
        mount: CredentialMount {
            addr: addr(),
            env: BTreeMap::from([("TOKEN".to_owned(), "sup3r-secret".to_owned())]),
            path_prefix: vec!["/s/bin".into()],
            redact: vec!["sup3r-secret".to_owned()],
            netrc: Some("/s/netrc".into()),
            helper: None,
        },
        helper: Some("0".to_owned()),
    }
}

/// A question may hold a secret in its input and an answer is one, so the
/// messages' `Debug` shows neither.
#[test]
fn a_question_to_a_credential_and_its_answer_come_back() {
    for operation in [None, Some("get".to_owned())] {
        let message = ask::ask_credential_to_pb(ask::AskCredential {
            helper: "0".to_owned(),
            operation: operation.clone(),
            input: b"sup3r-secret".to_vec(),
        });
        assert!(!format!("{message:?}").contains("sup3r"), "{message:?}");
        let got = ask::ask_credential_from_pb(sent(&message)).expect("read");
        assert_eq!((got.helper.as_str(), got.operation), ("0", operation));
        assert_eq!(got.input, b"sup3r-secret");
    }
    let bare = pb::AskCredentialRequest {
        helper: Some("0".to_owned()),
        ..Default::default()
    };
    let got = ask::ask_credential_from_pb(bare).expect("read");
    assert_eq!((got.operation, got.input), (None, Vec::new()));
    refused(
        ask::ask_credential_from_pb(pb::AskCredentialRequest::default()),
        "AskCredentialRequest.helper is missing",
    );

    let word = |bytes: usize| {
        ask::ask_credential_from_pb(pb::AskCredentialRequest {
            helper: Some("0".to_owned()),
            operation: Some("s".repeat(bytes)),
            ..Default::default()
        })
    };
    word(CREDENTIAL_OPERATION_MAX_BYTES).expect("as long as it may be");
    let why = word(CREDENTIAL_OPERATION_MAX_BYTES + 1).err();
    assert_eq!(
        format!("{:#}", why.expect("too long")),
        "AskCredentialRequest.operation: the operation of the helper request is over the 256-byte \
         bound"
    );

    let answer = ask::ask_credential_reply_to_pb(b"\xffsup3r-secret\n".to_vec());
    assert!(!format!("{answer:?}").contains("sup3r"), "{answer:?}");
    assert_eq!(
        ask::ask_credential_reply_from_pb(sent(&answer)),
        b"\xffsup3r-secret\n"
    );
}

fn run(target: &TargetDef) -> Run<'_> {
    Run {
        request_id: Some("r".to_owned()),
        target: Cow::Borrowed(target),
        run: 0,
        hashin: Some("0a-f".to_owned()),
        tree_root_path: "/w".into(),
        sandbox_dir: "/s".into(),
        sandbox_ws_dir: "/s/ws".into(),
        sandbox_pkg_dir: "/s/ws/a/b".into(),
        inputs: vec![staged()],
        source_map_file: Some("/s/map".into()),
        scratch: vec![ScratchMount {
            addr: addr(),
            path: ".cache/go".to_owned(),
            env: "GOCACHE".to_owned(),
            dir: "/h/scratch/1".into(),
        }],
        credentials: vec![credential()],
        templates: vec![ResolvedTemplate {
            text: "v=${read://a:b}".to_owned(),
            parts: vec![
                ResolvedPart::Text("v=".to_owned()),
                ResolvedPart::Reference {
                    text: "${read://a:b}".to_owned(),
                    value: "${HOME}".to_owned(),
                },
            ],
        }],
        allotment: Some(Allotment::new([
            ("cpu".to_owned(), "3".to_owned()),
            ("memory".to_owned(), "1073741824".to_owned()),
        ])),
        options: None,
    }
}

fn message() -> pb::RunRequest {
    run_to_pb(run(&def(None))).expect("crosses")
}

/// Nothing of an entrypoint's run is stored, so it has no key. A build's run
/// always has one: heph sends no build's run without a key, and a plugin
/// refuses one. So a plugin author who finds no key knows the kind of run.
#[test]
fn only_an_entrypoints_run_has_no_key() {
    let target = def(Some(false));
    let bare = |options| Run {
        hashin: None,
        options,
        ..run(&target)
    };
    let options = || Options {
        cwd: Some("/w".into()),
        base_env: None,
        args: None,
        stdio: attached::Stdio::Captured,
    };
    let told = sent(&run_to_pb(bare(Some(options()))).expect("crosses"));
    assert_eq!(told.hashin, None);
    assert_eq!(run_from_pb(told).expect("read").hashin, None);
    let missing = "RunRequest.hashin is missing, and only an entrypoint's run has none";
    refused(run_to_pb(bare(None)), missing);
    let mut lost = message();
    lost.hashin = None;
    refused(run_from_pb(sent(&lost)), missing);
    for options in [None, Some(options())] {
        let empty = Run {
            hashin: Some(String::new()),
            ..bare(options)
        };
        refused(
            run_to_pb(empty),
            "RunRequest.hashin is \"\", and it is 1 to 64 of `[a-z0-9-]`, the first a letter or a digit",
        );
    }
}

#[test]
fn a_run_comes_back_as_it_was_sent() {
    let target = def(None);
    comes_back(run(&target), run(&target));
    comes_back(odd_run(&target), odd_run(&target));
}

/// Unusual values that heph's own types allow. A driver linked into heph gets
/// them unchanged, so a plugin's driver has to as well.
fn odd_run(target: &TargetDef) -> Run<'_> {
    let mut run = run(target);
    run.request_id = Some(String::new());
    run.run = u32::MAX;
    run.tree_root_path = "/w //é\n/../w/".into();
    run.sandbox_dir = "/".into();
    run.inputs.push(StagedInput {
        origin_id: "|".to_owned(),
        filters: vec![String::new(), "/../*".to_owned()],
        annotations: BTreeMap::from([(String::new(), "\0\n".to_owned())]),
        unpack_dir: "/s/./a//b/".into(),
        entries: StagedEntries::Inline(Vec::new()),
        hashout: None,
        ..staged()
    });
    // Two that set the same variable.
    run.scratch.push(ScratchMount {
        path: "./a b//".to_owned(),
        dir: "/h/é /".into(),
        ..run.scratch[0].clone()
    });
    let env = [("=C:", ""), ("a b", "\0\n=")];
    run.credentials.push(Presented {
        mount: CredentialMount {
            env: env.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
            path_prefix: vec!["/s/b:in ".into(), "/s/b:in ".into()],
            redact: vec![String::new(), "a\nb".to_owned()],
            netrc: None,
            ..credential().mount
        },
        helper: None,
    });
    run.allotment = Some(Allotment::new([
        ("cpu".to_owned(), "1".to_owned()),
        ("memory".to_owned(), u64::MAX.to_string()),
    ]));
    run
}

fn comes_back(want: Run<'_>, sends: Run<'_>) {
    let got = run_from_pb(sent(&run_to_pb(sends).expect("crosses"))).expect("read");
    assert_eq!(got.request_id, want.request_id);
    assert_eq!(got.target.addr, want.target.addr);
    assert_eq!((got.run, &got.hashin), (want.run, &want.hashin));
    assert_eq!(got.tree_root_path, want.tree_root_path);
    assert_eq!(got.sandbox_dir, want.sandbox_dir);
    assert_eq!(got.sandbox_ws_dir, want.sandbox_ws_dir);
    assert_eq!(got.sandbox_pkg_dir, want.sandbox_pkg_dir);
    assert_eq!(got.inputs, want.inputs);
    assert_eq!(got.source_map_file, want.source_map_file);
    assert_eq!(got.credentials, want.credentials);
    assert_eq!(got.templates, want.templates);
    assert_eq!(got.allotment, want.allotment);
    assert!(got.options.is_none());
    let of = |s: &ScratchMount| (s.addr.clone(), s.path.clone(), s.env.clone(), s.dir.clone());
    let of = |all: &[ScratchMount]| all.iter().map(of).collect::<Vec<_>>();
    assert_eq!(of(&got.scratch), of(&want.scratch));
    // What a driver gets of an option with a reference. heph never looks for
    // another reference in a value that it put in.
    assert_eq!(got.templates[0].value(), "v=${HOME}");
}

/// An option that heph resolved becomes a template that keeps the author's text
/// and each value apart. If the parts are not known, the conversion fails, and
/// the error does not show the value.
#[test]
fn a_resolved_option_keeps_its_parts() {
    let text = "v=${read://a:b}";
    let value = hcore::template::substitute(text, &["read"], |_| Ok("${HOME}".to_owned()));
    let value = value.expect("substituted");
    assert_eq!(
        ResolvedTemplate::of(text, &value).expect("its parts"),
        run(&def(None)).templates[0]
    );
    let whole = "v=MARKER".to_owned().into();
    let error = ResolvedTemplate::of(text, &whole).expect_err("no parts");
    let error = format!("{error:#}");
    assert!(error.contains(text) && !error.contains("MARKER"), "{error}");
}

/// Every form of path that heph's scratch driver takes. The empty one is a
/// scratch directory that only sets its variable, such as the module cache of
/// `go.download`.
#[test]
fn a_scratch_path_crosses_as_its_author_wrote_it() {
    for path in ["", ".cache/go", "./cache", "cache/", "a//b", "a/../b"] {
        let target = def(None);
        let mut run = run(&target);
        run.scratch[0].path = path.to_owned();
        let got = run_from_pb(sent(&run_to_pb(run).expect(path))).expect(path);
        assert_eq!(got.scratch[0].path, path);
    }
}

/// A field that the schema allows to be absent reads as absent, not as empty.
/// An absent allotment means that heph does not say what it reserved.
#[test]
fn what_is_absent_stays_absent() {
    let mut m = message();
    m.request_id = None;
    m.source_map_file = None;
    m.allotment = Default::default();
    m.inputs[0].hashout = None;
    m.credentials[0].netrc = None;
    let got = run_from_pb(sent(&m)).expect("read");
    assert_eq!(got.request_id, None);
    assert_eq!(got.source_map_file, None);
    assert_eq!(got.allotment, None);
    assert_eq!(got.inputs[0].hashout, None);
    assert_eq!(got.credentials[0].mount.netrc, None);
}

fn one_entry(path: &[u8], kind: i32) -> Option<Entries> {
    let entry = pb::InputEntry {
        path: Some(path.to_vec()),
        source: Some(path.to_vec()),
        kind: Some(kind.into()),
        ..Default::default()
    };
    let entries = vec![entry];
    Some(Entries::EntriesInline(Box::new(pb::InputEntries {
        entries,
        ..Default::default()
    })))
}

/// A list in the message arrives unchanged, also when it is empty. A path need not be UTF-8.
#[test]
fn a_list_of_files_crosses_in_the_message() {
    let entry = |path: &[u8], kind| InputEntry {
        path: OsString::from_vec(path.to_vec()).into(),
        source: "/stage/a".into(),
        kind,
    };
    let some = vec![
        entry(b"/s/ws/b\xff\n", pb::EntryKind::Tree),
        entry(b"/s/ws/a", pb::EntryKind::Symlink),
        entry(b"/s/ws/c", pb::EntryKind::File),
    ];
    let target = def(None);
    for list in [some, Vec::new()] {
        let mut run = run(&target);
        run.inputs[0].entries = StagedEntries::Inline(list.clone());
        let got = run_from_pb(sent(&run_to_pb(run).expect("sent"))).expect("read");
        assert_eq!(got.inputs[0].entries, StagedEntries::Inline(list));
    }
}

/// A protobuf `oneof` holds one arm. If a sender writes both, the reader keeps
/// the last.
#[test]
fn of_two_lists_the_last_holds() {
    use buffa::Message as _;
    let input = |entries| pb::RunInput {
        entries,
        ..Default::default()
    };
    let list = one_entry(b"/s/a", 1);
    let file = Some(Entries::EntriesFile("/s/list".to_owned()));
    for [first, last] in [[&list, &file], [&file, &list]] {
        let both = [first, last].map(|e| input(e.clone()).encode_to_vec());
        let got = pb::RunInput::decode_from_slice(&both.concat()).expect("decoded");
        assert_eq!(&got.entries, last);
    }
}

#[test]
fn a_run_that_breaks_a_rule_is_refused() {
    type Change = fn(&mut pb::RunRequest);
    let cases: &[(Change, &str)] = &[
        (|m| m.run = None, "RunRequest.run is missing"),
        (
            |m| m.target = Default::default(),
            "RunRequest.target is missing",
        ),
        (
            |m| m.sandbox_dir = Some("s".to_owned()),
            "RunRequest.sandbox_dir is \"s\", which is no absolute path",
        ),
        (
            |m| m.inputs[0].r#type = None,
            "RunRequest.inputs[0]: RunInput.type is missing",
        ),
        (
            |m| m.inputs[0].r#type = Some(pb::InputArtifactType::Unspecified.into()),
            "RunRequest.inputs[0]: RunInput.type is missing",
        ),
        (
            |m| m.inputs[0].entries = None,
            "RunRequest.inputs[0]: RunInput.entries is missing",
        ),
        (
            |m| m.inputs[0].entries = Some(Entries::EntriesFile("s".to_owned())),
            "RunRequest.inputs[0]: RunInput.entries_file is \"s\", which is no absolute path",
        ),
        (
            |m| m.inputs[0].entries = one_entry(b"/s/../a", pb::EntryKind::File as i32),
            "RunRequest.inputs[0]: RunInput.entries_inline: InputEntries.entries[0]: \
             InputEntry.path: \"/s/../a\" has a `.` or a `..`",
        ),
        (
            |m| m.inputs[0].entries = one_entry(b"/s/a", 0),
            "RunRequest.inputs[0]: RunInput.entries_inline: InputEntries.entries[0]: \
             InputEntry.kind is missing",
        ),
        (
            |m| m.inputs[0].entries = one_entry(b"/s/a", 9),
            "RunRequest.inputs[0]: RunInput.entries_inline: InputEntries.entries[0]: \
             InputEntry.kind has the value 9, which is unknown",
        ),
        // An empty hash is not the same as an absent one.
        (
            |m| m.inputs[0].hashout = Some(String::new()),
            "RunRequest.inputs[0]: RunInput.hashout is empty",
        ),
        (
            |m| m.inputs[0].source_addr = Default::default(),
            "RunRequest.inputs[0]: RunInput.source_addr is missing",
        ),
        (
            |m| m.scratch[0].addr = Default::default(),
            "RunRequest.scratch[0]: ScratchMount.addr is missing",
        ),
        (
            |m| m.scratch[0].path = None,
            "RunRequest.scratch[0]: ScratchMount.path is missing",
        ),
        (
            |m| m.scratch[0].env = None,
            "RunRequest.scratch[0]: ScratchMount.env is missing",
        ),
        // Refused, not dropped: heph's own type always has the directory.
        (
            |m| m.scratch[0].dir = None,
            "RunRequest.scratch[0]: ScratchMount.dir is missing",
        ),
        (
            |m| m.credentials[0].addr = Default::default(),
            "RunRequest.credentials[0]: CredentialMount.addr is missing",
        ),
        (
            |m| m.templates[0].parts[0].part = None,
            "RunRequest.templates[0]: ResolvedTemplate.parts[0]: ResolvedPart.part is missing",
        ),
        (
            |m| m.allotment = pb::Allotment::default().into(),
            "RunRequest.allotment: Allotment.pools has no `cpu`",
        ),
    ];
    for (change, says) in cases {
        let mut m = message();
        change(&mut m);
        // Not through `sent`: its check, the session's, refuses some of them first.
        refused(run_from_pb(m), says);
    }
    for hashin in ["", "-a", "A", "a/b", &"a".repeat(65)] {
        let mut m = message();
        m.hashin = Some(hashin.to_owned());
        assert!(run_from_pb(sent(&m)).is_err(), "{hashin:?}");
    }
    for amount in ["", "0", "03", "+3", "-1", "1.5", "2G"] {
        let mut m = message();
        let pools = &mut m.allotment.as_option_mut().expect("there").pools;
        pools.insert("cpu".to_owned(), amount.to_owned());
        assert!(run_from_pb(sent(&m)).is_err(), "{amount:?}");
    }
}

/// The message leaves out two things that heph's own `RunInput` holds: the
/// annotations that `Input` has a field for, and the hash of an unhashed input.
#[test]
fn an_input_shows_what_the_def_says_of_it() {
    let input = |annotations: &[(&str, &str)]| RunInput {
        artifact: inputartifact::InputArtifact {
            r#type: inputartifact::Type::Support,
            origin_id: "o".to_owned(),
            content: Arc::new(raw("x", Type::Output)),
        },
        hash: Default::default(),
        origin_id: "o".to_owned(),
        source_addr: addr(),
        filters: vec![],
        annotations: annotations
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    };
    let none = || StagedEntries::Inline(Vec::new());
    let of = |i: &RunInput| StagedInput::of(i, "/u".into(), none());
    let i = input(&[
        ("read_only", "true"),
        ("stage_per_file", "true"),
        ("unpack_root", "r"),
        ("source_map", "true"),
        ("heph.deferred.src", ""),
        ("mine", "1"),
    ]);
    let got = of(&i).expect("staged");
    assert_eq!(got.r#type, inputartifact::Type::Support);
    assert_eq!(
        got.annotations,
        BTreeMap::from([("mine".to_owned(), "1".to_owned())])
    );
    assert_eq!(got.hashout.as_deref(), Some("hash"));
    // The key does not hold the hash of this content, so the hash does not
    // cross. Nor does the text that the key may hold instead.
    for hash in [
        InputHash::Unhashed,
        InputHash::KeyedOnInputs("hashin:1".into()),
    ] {
        let mut uncovered = i.clone();
        uncovered.hash = hash;
        assert_eq!(of(&uncovered).expect("staged").hashout, None);
    }
    // A scratch directory and a credential have no artifact in the sandbox.
    for name in ["scratch", "credential"] {
        assert!(of(&input(&[(name, "true")])).is_err(), "{name}");
    }
}

#[test]
fn no_secret_is_in_debug_output() {
    let options = Options {
        cwd: None,
        base_env: Some(vec![("TOKEN".into(), "sup3r-secret".into())]),
        args: None,
        stdio: Stdio::Captured,
    };
    let mut target_run = run(&def(Some(false))).options;
    assert!(target_run.is_none());
    target_run = Some(options);
    let shown = format!("{target_run:?}");
    assert!(
        shown.contains("TOKEN") && !shown.contains("sup3r"),
        "{shown}"
    );
    let shown = format!("{:?}", credential());
    assert!(
        shown.contains("TOKEN") && !shown.contains("sup3r"),
        "{shown}"
    );
    let mut m = message();
    let read = ResolvedTemplate {
        text: "${read://a:b}".to_owned(),
        parts: vec![ResolvedPart::Reference {
            text: "${read://a:b}".to_owned(),
            value: "sup3r-secret".to_owned(),
        }],
    };
    let shown = format!("{read:?}");
    assert!(
        shown.contains("read://a:b") && !shown.contains("sup3r"),
        "{shown}"
    );
    m.templates = vec![resolved_template_to_pb(read)];
    let shown = format!("{m:?}");
    assert!(!shown.contains("sup3r"), "{shown}");
}

// ---- Options ----

fn foreground() -> Foreground {
    let dispositions = vec![
        (Signal::from_raw(2), Disposition::Ignore),
        (Signal::from_raw(13), Disposition::Default),
    ];
    Foreground::new(signal_channel().1, dispositions)
        .with_nofile(Some(256))
        .with_blocked(vec![Signal::from_raw(1)])
}

fn caller() -> Caller {
    Caller {
        dispositions: vec![
            (Signal::from_raw(2), Disposition::Ignore),
            (Signal::from_raw(13), Disposition::Default),
        ],
        nofile: Some(256),
        blocked: vec![Signal::from_raw(1)],
    }
}

fn cross(target: &TargetDef, options: Options) -> anyhow::Result<Options> {
    let mut r = run(target);
    r.options = Some(options);
    Ok(run_from_pb(sent(&run_to_pb(r)?))?.options.expect("there"))
}

#[test]
fn the_callers_side_of_a_run_crosses() {
    let odd = OsString::from_vec(vec![b'v', 0xff]);
    let env = vec![
        (OsString::from("B"), odd.clone()),
        (OsString::from("A"), OsString::new()),
        (OsString::from("B"), OsString::from("later")),
        (odd.clone(), OsString::from("its name is no text")),
    ];
    let args = vec![odd, OsString::new(), OsString::from("last")];
    let options = RunOptions::default()
        .with_cwd(PathBuf::from(OsString::from_vec(b"/c/\xff".to_vec())))
        .with_base_env(env.clone())
        .with_args(args.clone())
        .with_stdio(RunStdio::Inherit(foreground()));
    let options = Options::of(&options, None).expect("data").expect("some");
    let got = cross(&def(Some(false)), options).expect("crosses");
    assert_eq!(
        got.cwd.expect("cwd").into_os_string().into_vec(),
        b"/c/\xff"
    );
    assert_eq!(got.base_env, Some(env));
    assert_eq!(got.args, Some(args));
    assert_eq!(got.stdio, Stdio::Inherited(caller()));
    let back = caller().foreground(signal_channel().1);
    assert_eq!(back.dispositions, caller().dispositions);
    assert_eq!((back.nofile, back.blocked), (Some(256), caller().blocked));

    // Empty is not absent.
    let options = |args, base_env| Options {
        cwd: None,
        base_env,
        args,
        stdio: Stdio::Captured,
    };
    let target = def(Some(false));
    let got = cross(&target, options(Some(vec![]), Some(vec![]))).expect("crosses");
    assert_eq!((got.args, got.base_env), (Some(vec![]), Some(vec![])));
    let got = cross(&target, options(None, None)).expect("crosses");
    assert_eq!((got.args, got.base_env), (None, None));

    // A build's run has the default options, and sends none.
    let default = Options::of(&RunOptions::default(), None).expect("data");
    assert!(default.is_none());
}

#[test]
fn only_an_entrypoint_gets_options_and_only_one_that_offered_it_a_terminal() {
    let options = |stdio| Options {
        cwd: None,
        base_env: None,
        args: None,
        stdio,
    };
    let terminal = || Stdio::Terminal {
        path: "/dev/ttys004".into(),
        caller: caller(),
    };
    let got = cross(&def(Some(true)), options(terminal())).expect("crosses");
    assert_eq!(got.stdio, terminal());
    refused(
        cross(&def(Some(false)), options(terminal())),
        "RunOptions.terminal is there, and //a/b:c does not say `Entrypoint.offers_pty`",
    );
    refused(
        cross(&def(None), options(Stdio::Captured)),
        "RunRequest.options is there, and //a/b:c has no entrypoint",
    );
    // The reader's side of the same rule.
    let mut m = message();
    let captured = pb::run_options::Captured::default();
    m.options = pb::RunOptions {
        stdio: Some(pb::run_options::Stdio::from(captured)),
        ..Default::default()
    }
    .into();
    refused(
        run_from_pb(sent(&m)),
        "RunRequest.options is there, and //a/b:c has no entrypoint",
    );
    m.options = pb::RunOptions::default().into();
    refused(
        run_from_pb(m),
        "RunRequest.options: RunOptions.stdio is missing",
    );
}

#[test]
fn a_variable_has_a_name_and_both_sides_refuse_one_without() {
    let empty = "EnvVar.key is empty";
    // `std::env::vars_os` gives `=C:` for a caller whose environment has it.
    for key in ["=C:", "=", "A=b", "BASH_FUNC_x%%"] {
        let sent = env_var_to_pb((key.into(), "v".into())).expect(key);
        let got = env_var_from_pb(sent).expect(key);
        assert_eq!(got, (key.into(), "v".into()));
    }
    for (key, says) in [
        ("", empty),
        ("A\0sup3r", "EnvVar.key has a zero byte in it"),
    ] {
        refused(env_var_to_pb((key.into(), "v".into())), says);
        refused(
            env_var_from_pb(pb::EnvVar {
                key: Some(key.into()),
                ..Default::default()
            }),
            says,
        );
    }
    refused(
        env_var_from_pb(pb::EnvVar::default()),
        "EnvVar.key is missing",
    );
}

#[test]
fn a_signal_is_there_once_and_both_sides_refuse_one_twice() {
    let options = |caller| Options {
        cwd: None,
        base_env: None,
        args: None,
        stdio: Stdio::Inherited(caller),
    };
    let target = def(Some(false));
    let mut twice = caller();
    twice
        .dispositions
        .push((Signal::from_raw(2), Disposition::Default));
    refused(
        cross(&target, options(twice)),
        "CallerProcess.dispositions has signal 2 twice",
    );

    let mut r = run(&target);
    r.options = Some(options(caller()));
    let m = run_to_pb(r).expect("crosses");
    type Change = fn(&mut Vec<pb::SignalDispositionEntry>);
    let cases: [(Change, &str); 3] = [
        (|d| d.push(d[0].clone()), " has signal 2 twice"),
        (
            |d| d[1].signal = None,
            "[1]: SignalDispositionEntry.signal is missing",
        ),
        (
            |d| d[1].disposition = None,
            "[1]: SignalDispositionEntry.disposition is missing",
        ),
    ];
    for (change, says) in cases {
        let mut m = m.clone();
        let Some(pb::run_options::Stdio::Inherited(inherited)) =
            &mut m.options.get_or_insert_default().stdio
        else {
            panic!("inherited");
        };
        change(&mut inherited.caller.get_or_insert_default().dispositions);
        let of = "RunRequest.options: RunOptions.Inherited.caller: CallerProcess.dispositions";
        refused(run_from_pb(sent(&m)), &format!("{of}{says}"));
    }
}

#[test]
fn events_and_input_cross() {
    for e in [
        Event::ClockStarted,
        Event::ClockStopped,
        Event::Stopped,
        Event::Exited,
    ] {
        assert_eq!(event_from_pb(sent(&event_to_pb(e))).expect("read"), e);
    }
    refused(
        event_from_pb(pb::EventRequest::default()),
        "EventRequest.event is missing",
    );
    for i in [
        NextInput::Stdin(vec![0, 0xff]),
        NextInput::StdinEnd,
        NextInput::Signal(Signal::from_raw(28)),
        NextInput::Continue,
    ] {
        let m = next_input_to_pb(i.clone()).expect("crosses");
        assert_eq!(next_input_from_pb(sent(&m)).expect("read"), i);
    }
    refused(
        next_input_from_pb(pb::NextInputReply::default()),
        "NextInputReply.input is missing",
    );
    for bytes in [vec![], vec![0; crate::limits::STDIN_MAX_BYTES + 1]] {
        next_input_to_pb(NextInput::Stdin(bytes)).expect_err("too few or too many");
    }
}

// ---- How it ended ----

fn raw(name: &str, r#type: Type) -> OutputArtifact {
    OutputArtifact {
        group: "g".to_owned(),
        name: name.to_owned(),
        r#type,
        content: Content::Raw(ContentRaw {
            data: vec![1, 2],
            path: "a/x".to_owned(),
            x: true,
        }),
        hashout: "hash".to_owned(),
    }
}

/// Every kind of artifact a plugin can hand over.
fn artifacts() -> Vec<OutputArtifact> {
    let with = |name: &str, t, content| OutputArtifact {
        content,
        ..raw(name, t)
    };
    vec![
        raw("raw", Type::Output),
        with(
            "plain",
            Type::Output,
            Content::Raw(ContentRaw {
                data: vec![],
                path: "b".to_owned(),
                x: false,
            }),
        ),
        with(
            "log",
            Type::Log,
            Content::File(ContentFile {
                source_path: "/s/log".to_owned(),
                out_path: "log".to_owned(),
                x: true,
                passthrough: true,
            }),
        ),
        OutputArtifact {
            group: String::new(),
            hashout: String::new(),
            ..with(
                "t",
                Type::SupportFile,
                Content::TarPath(ContentPath::owned("/s/t.tar")),
            )
        },
    ]
}

/// What heph receives of [`artifacts`]. A file belongs to the plugin: heph copies
/// it, and never takes it (`owned`) or reads it in place (`passthrough`). heph
/// reads the executable bit from the file itself.
const ARRIVED: [&str; 4] = [
    "group=g name=raw type=Output hashout=hash raw data=[1, 2] path=a/x x=true",
    "group=g name=plain type=Output hashout=hash raw data=[] path=b x=false",
    "group=g name=log type=Log hashout=hash file source=/s/log out=log x=false passthrough=false",
    "group= name=t type=SupportFile hashout= tar path=/s/t.tar owned=false",
];

/// Everything of an artifact, as text: heph's type has no equality.
fn told(a: &OutputArtifact) -> String {
    let content = match &a.content {
        Content::Raw(r) => format!("raw data={:?} path={} x={}", r.data, r.path, r.x),
        Content::File(f) => {
            let ContentFile {
                source_path,
                out_path,
                x,
                passthrough,
            } = f;
            format!("file source={source_path} out={out_path} x={x} passthrough={passthrough}")
        }
        Content::TarPath(p) => format!("tar path={} owned={}", p.path, p.owned),
        Content::CpioPath(_) | Content::View(_) | Content::InProcess(_) => "other".to_owned(),
    };
    format!(
        "group={} name={} type={:?} hashout={} {content}",
        a.group, a.name, a.r#type, a.hashout
    )
}

fn told_all(a: &[OutputArtifact]) -> Vec<String> {
    a.iter().map(told).collect()
}

fn passed(m: pb::RunReply) -> anyhow::Result<RunResponse> {
    match run_reply_from_pb(m, &all())? {
        Ended::Passed(r) => Ok(r),
        Ended::Failed(f) => Err(f.error),
    }
}

#[test]
fn a_run_that_passed_hands_over_what_it_made() {
    let response = RunResponse {
        artifacts: artifacts(),
        host_paths: HostPath::list(["/nix/store/b", "/nix/store/a"]).expect("paths"),
        ..Default::default()
    };
    let mut m = run_output_to_pb(&response).expect("crosses");
    let host_paths = |r: &RunResponse| {
        let paths = r.host_paths.iter().map(HostPath::as_str);
        paths.map(str::to_owned).collect::<Vec<_>>()
    };
    let got = passed(sent(&m)).expect("passed");
    assert_eq!(told_all(&got.artifacts), ARRIVED);
    assert_eq!(host_paths(&got), ["/nix/store/a", "/nix/store/b"]);

    // heph does not rely on a plugin to sort them.
    if let Some(pb::run_reply::Outcome::Output(o)) = &mut m.outcome {
        o.host_paths = ["/b", "/a", "/a"].map(str::to_owned).to_vec();
    }
    assert_eq!(host_paths(&passed(sent(&m)).expect("passed")), ["/a", "/b"]);
}

/// The plugin sends only the required fields of the artifact.
#[test]
fn what_an_artifact_leaves_out_is_empty_or_no() {
    let file = pb::ContentRaw {
        path: Some("a".to_owned()),
        ..Default::default()
    };
    let said = pb::OutputArtifactRef {
        name: Some("n".to_owned()),
        r#type: Some(pb::ArtifactType::Output.into()),
        content: Some(file.into()),
        ..Default::default()
    };
    let got = output_artifact_from_pb(sent(&said)).expect("read");
    assert_eq!(
        told(&got),
        "group= name=n type=Output hashout= raw data=[] path=a x=false"
    );
}

#[test]
fn an_output_that_breaks_a_rule_is_refused() {
    let reply = |artifacts: Vec<OutputArtifact>| {
        run_output_to_pb(&RunResponse {
            artifacts,
            ..Default::default()
        })
    };
    // The store appends these suffixes to a name, so the two artifacts would be
    // one file.
    for other in ["a", "a.tar", "a.zst", "a.raw", "a.tar.zst", "a.tar.raw"] {
        let two = vec![raw("a", Type::Output), raw(other, Type::Output)];
        // The plugin sends them, and heph refuses.
        assert!(passed(reply(two).expect("sent")).is_err(), "{other}");
    }
    let fine = vec![
        raw("a", Type::Output),
        raw("a", Type::Log),
        raw("a.txt", Type::Output),
        raw("ab.tar", Type::Output),
    ];
    passed(reply(fine).expect("sent")).expect("four names");
    for name in ["", "a/b", "a\0", &"a".repeat(129)] {
        let m = reply(vec![raw(name, Type::Output)]).expect("sent");
        assert!(passed(m).is_err(), "{name:?}");
    }
    // What a target with such an `out` hands over.
    for (name, path) in [
        ("my report.txt", "app/my report.txt"),
        ("é", "app/é"),
        ("a+b@c", "app/./a+b@c"),
        ("x", "app//gen/../x"),
        ("x", "app/x/"),
    ] {
        let mut a = raw(name, Type::Output);
        a.content = Content::Raw(ContentRaw::new(Vec::new(), path));
        let got = passed(reply(vec![a]).expect("sent")).expect(path);
        assert_eq!(got.artifacts[0].name, name);
        let same = matches!(&got.artifacts[0].content, Content::Raw(raw) if raw.path == path);
        assert!(same, "{path:?} arrives as it was sent");
    }

    let m = reply(vec![raw("a", Type::Output)]).expect("crosses");
    let with = |change: &dyn Fn(&mut pb::RunOutput)| {
        let mut m = m.clone();
        if let Some(pb::run_reply::Outcome::Output(o)) = &mut m.outcome {
            change(o);
        }
        // Every change breaks a rule. One that was not applied passes here, and
        // the caller sees that.
        passed(m).map(|r| r.host_paths.len())
    };
    refused(
        with(&|o| o.artifacts[0].name = None),
        "RunOutput.artifacts[0]: OutputArtifactRef.name is missing",
    );
    let file = |source: Option<&str>, out: Option<&str>| pb::ContentFile {
        source_path: source.map(str::to_owned),
        out_path: out.map(str::to_owned),
        ..Default::default()
    };
    let raw_at = |path: Option<&str>| pb::ContentRaw {
        path: path.map(str::to_owned),
        ..Default::default()
    };
    let outside = "is \"../x\", and it is relative and stays in the workspace";
    type Change<'c> = &'c dyn Fn(&mut pb::OutputArtifactRef);
    let cases: [(Change<'_>, &str); 8] = [
        (
            &|a| a.content = None,
            "OutputArtifactRef.content is missing",
        ),
        (
            &|a| a.hashout = Some(String::new()),
            "OutputArtifactRef.hashout is empty",
        ),
        (&|a| a.r#type = None, "OutputArtifactRef.type is missing"),
        (
            &|a| a.content = Some(file(None, Some("x")).into()),
            "ContentFile.source_path is missing",
        ),
        (
            &|a| a.content = Some(file(Some("/s/x"), None).into()),
            "ContentFile.out_path is missing",
        ),
        (
            &|a| a.content = Some(raw_at(None).into()),
            "ContentRaw.path is missing",
        ),
        // heph writes the file to this path, so the path must not leave the
        // target's own outputs.
        (
            &|a| a.content = Some(file(Some("/s/x"), Some("../x")).into()),
            &format!("ContentFile.out_path {outside}"),
        ),
        (
            &|a| a.content = Some(raw_at(Some("../x")).into()),
            &format!("ContentRaw.path {outside}"),
        ),
    ];
    for (change, says) in cases {
        let says = format!("RunOutput.artifacts[0]: the artifact \"a\": {says}");
        refused(with(&|o| change(&mut o.artifacts[0])), &says);
    }
    refused(
        with(&|o| o.host_paths = vec!["/a/".to_owned()]),
        "RunOutput.host_paths[0]: \"/a/\" has an empty part",
    );
    with(&|o| o.host_paths = vec!["a".to_owned()]).expect_err("relative");
    with(&|o| o.host_paths = vec!["/a".to_owned(); 65]).expect_err("too many");
    refused(
        run_reply_from_pb(pb::RunReply::default(), &all()).map(|_| ()),
        "RunReply.outcome is missing",
    );
}

fn failed(m: &pb::RunReply) -> Failed {
    only_failed(run_reply_from_pb(sent(m), &all()).expect("read"))
}

fn only_failed(ended: Ended) -> Failed {
    match ended {
        Ended::Failed(f) => Some(f),
        Ended::Passed(_) => None,
    }
    .expect("it failed")
}

/// The failure of the target's process crosses with its exit and the artifacts
/// that the run kept. An artifact that cannot cross, a cpio archive, is left out.
#[test]
fn a_failed_run_keeps_its_exit_and_what_can_cross() {
    let mut kept = artifacts();
    kept.push(OutputArtifact {
        content: Content::CpioPath(ContentPath::borrowed("/s/c")),
        ..raw("c", Type::Output)
    });
    let exit = Exit::Code(3);
    let error = anyhow::Error::new(ProcessFailed::new("exit status: 3", Some(exit)));
    let error = hplugin::error::with_failure_artifacts(error, kept);
    let got = failed(&run_failure_to_pb(&error, &all()));
    assert_eq!(got.exit, Some(exit));
    assert_eq!(told_all(&got.artifacts), ARRIVED);
}

/// Whatever a plugin got wrong in one artifact, heph keeps the message, the exit
/// and the log beside it.
#[test]
fn an_artifact_that_cannot_be_read_costs_a_failure_nothing() {
    let bad = |change: fn(&mut pb::OutputArtifactRef)| {
        let mut a = output_artifact_to_pb(&raw("bad", Type::Output)).expect("crosses");
        change(&mut a);
        a
    };
    for (exit, says) in [
        (Some(Exit::Code(0)), "process exited with status 0"),
        (Some(Exit::Code(-1)), "process exited with status -1"),
        (Some(Exit::Code(255)), "process exited with status 255"),
        (
            Some(Exit::Signal(15)),
            "process was killed by signal 15 (SIGTERM)",
        ),
        (None, "process failed: gone"),
    ] {
        let error = anyhow::Error::new(ProcessFailed::new("gone", exit)).context("running //p:t");
        let error = hplugin::error::with_failure_artifacts(error, vec![raw("l", Type::Log)]);
        let mut m = run_failure_to_pb(&error, &all());
        let kept = |m: &mut pb::RunReply, bad: Vec<pb::OutputArtifactRef>| {
            if let Some(pb::run_reply::Outcome::Failure(f)) = &mut m.outcome {
                f.artifacts.splice(0..0, bad);
                assert!(f.artifacts.len() > 1, "a bad one and the log");
            }
        };
        let holds = |got: Failed| {
            assert_eq!(got.exit, exit);
            assert_eq!(
                told_all(&got.artifacts),
                ["group=g name=l type=Log hashout=hash raw data=[1, 2] path=a/x x=true"]
            );
            // The outermost error only holds the artifacts, and its text is empty.
            let text = format!("{:#}", got.error);
            assert_eq!(text, format!(": running //p:t: {says}"));
        };
        let refused = vec![
            bad(|a| a.name = None),
            bad(|a| a.name = Some("a/b".to_owned())),
            bad(|a| a.r#type = None),
            bad(|a| a.hashout = Some(String::new())),
            bad(|a| a.content = Some(pb::output_artifact_ref::Content::TarPath("t".to_owned()))),
        ];
        kept(&mut m, refused);
        holds(failed(&m));
        // Not through `sent`: a session refuses a whole message that has this one.
        kept(&mut m, vec![pb::OutputArtifactRef::default()]);
        let ended = run_reply_from_pb(m, &all()).expect("read");
        holds(only_failed(ended));
    }
}

/// The exit of another program in the error is not the target's.
#[test]
fn a_failure_without_an_exit_has_none() {
    let error = anyhow::Error::new(ProcessFailed::new("", Some(Exit::Code(3))));
    let mut m = run_failure_to_pb(&error, &all());
    if let Some(pb::run_reply::Outcome::Failure(f)) = &mut m.outcome {
        f.exit = Default::default();
    }
    let got = failed(&m);
    assert_eq!(got.exit, None);
    assert_eq!(
        hplugin::error::process_exit(&got.error),
        Some(Exit::Code(3))
    );
    refused(
        run_reply_from_pb(
            pb::RunReply {
                outcome: Some(pb::run_reply::Outcome::from(pb::RunFailure::default())),
                ..Default::default()
            },
            &all(),
        )
        .map(|_| ()),
        "RunFailure.error is missing",
    );
}

// ---- An artifact to read ----

#[test]
fn an_artifacts_path_is_given_only_where_that_was_agreed_on() {
    use crate::protocol::features::{ALL, ARTIFACT_LOCAL_PATH};
    let info = ArtifactInfo {
        artifact: 1,
        hashout: "h".to_owned(),
        byte_size: Some(7),
        path: Some("/h/a.tar".into()),
        group: String::new(),
    };
    let without = ArtifactInfo {
        path: None,
        ..info.clone()
    };
    let m = artifact_info_to_pb(info.clone(), &all());
    assert_eq!(artifact_info_from_pb(sent(&m)).expect("read"), info);

    let off = Features::new(ALL, |f| {
        (f.name == ARTIFACT_LOCAL_PATH.name).then_some(crate::feature::Why::HostCannotCarry)
    });
    let m = artifact_info_to_pb(info.clone(), &off);
    assert_eq!(m.path, None);
    assert_eq!(artifact_info_from_pb(m).expect("read"), without);

    let odd = ArtifactInfo {
        path: Some(PathBuf::from(OsString::from_vec(b"/h/\xff".to_vec()))),
        ..info
    };
    assert_eq!(artifact_info_to_pb(odd, &all()).path, None);
}
