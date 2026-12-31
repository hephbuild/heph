//! Each call of a source and each question it asks heph, there and back, and what is refused.

use super::super::super::testing::{refused, sent};
use super::super::tests::{SECRET, hides, material, same_material, strings};
use super::*;
use buffa::EnumValue;
use serde_json::json;

/// `v` after a round trip through heph's own JSON.
fn today<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> T {
    serde_json::from_value(serde_json::to_value(v).expect("json")).expect("json")
}

fn as_json(v: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(v).expect("json")
}

/// A string that looks like a reference is a text in a source's config.
fn config() -> serde_json::Value {
    json!({
        "run": ["tool", "${read://o:v}", ""],
        "env": {"B": "${env:B}", "A": "x"},
        "ttl": 3600,
        "none": null,
    })
}

fn kinds() -> Vec<MaterialKindDecl> {
    vec![
        MaterialKindDecl::new("bearer", &["token"], &["scope"]).with_aliases("token", &["TOKEN"]),
        MaterialKindDecl::new("files", &[], &[]),
    ]
}

fn context() -> Context {
    Context {
        cx: 7,
        state_dir: Some("/home/u/.heph/state/ab".into()),
        kinds: kinds(),
    }
}

fn bare_context() -> Context {
    Context {
        cx: 0,
        state_dir: None,
        kinds: vec![],
    }
}

fn template() -> pb::Value {
    config_to_pb(&json!("${read://o:v}"), "Value", Templates::Allowed).expect("out")
}

/// `result` failed, and at `field`.
#[track_caller]
fn refused_at<T>(result: anyhow::Result<T>, field: &str) {
    let e = format!("{:#}", result.err().expect(field));
    assert!(e.starts_with(field), "{e}");
}

// ---- yields ----

#[test]
fn yields_crosses() {
    let m = sent(&yields_request_to_pb(&config(), &kinds()).expect("out"));
    let (back, back_kinds) = yields_request_from_pb(m.clone()).expect("back");
    assert_eq!(back.to_string(), config().to_string());
    assert_eq!(back_kinds, kinds());

    let mut templated = m.clone();
    templated.config = template().into();
    refused_at(yields_request_from_pb(templated), "YieldsRequest.config");
    let mut without = m;
    without.config = None.into();
    refused(
        yields_request_from_pb(without),
        "YieldsRequest.config is missing",
    );

    let names = |names: &[&str]| strings(names).into_iter().collect();
    for y in [
        Yield::Fields(names(&["token", "a"])),
        Yield::Fields(names(&[])),
        Yield::Files(names(&["key"])),
        Yield::Deferred,
    ] {
        let back = yields_reply_from_pb(sent(&yields_reply_to_pb(y.clone()))).expect("back");
        assert_eq!(back, y);
        assert_eq!(back, today(&y));
    }
}

#[test]
fn a_yield_that_says_nothing_or_twice_is_refused() {
    use pb::yields_reply::{Names, Yields};
    let reply = |yields| {
        yields_reply_from_pb(pb::YieldsReply {
            yields,
            ..Default::default()
        })
    };
    let twice = || {
        Box::new(Names {
            names: strings(&["b", "a", "b"]),
            ..Default::default()
        })
    };
    refused(reply(None), "YieldsReply.yields is missing");
    refused(
        reply(Some(Yields::Fields(twice()))),
        "YieldsReply.fields has \"b\" twice",
    );
    refused(
        reply(Some(Yields::Files(twice()))),
        "YieldsReply.files has \"b\" twice",
    );
}

// ---- The calls with a context ----

/// In each of the four calls, the context and the config arrive. The error for
/// a missing or invalid part names the field.
#[test]
fn a_context_and_a_config_cross() {
    macro_rules! crosses {
        ($name:literal, $to:expr, $from:expr) => {
            for context in [context(), bare_context()] {
                let m = sent(&$to(&context, &config()).expect("out"));
                assert_eq!(m.context.cx, Some(context.cx));
                let (back, back_config) = $from(m).expect("back");
                assert_eq!(back, context);
                assert_eq!(back_config.to_string(), config().to_string());
            }
            let m = $to(&context(), &config()).expect("out");
            let mut without = m.clone();
            without.context = None.into();
            refused($from(without), concat!($name, ".context is missing"));
            let mut without = m.clone();
            without.context.get_or_insert_default().cx = None;
            refused(
                $from(without),
                concat!($name, ".context: SourceContext.cx is missing"),
            );
            let mut without = m.clone();
            without.config = None.into();
            refused($from(without), concat!($name, ".config is missing"));
            let mut templated = m;
            templated.config = template().into();
            refused_at($from(templated), concat!($name, ".config"));
        };
    }
    crosses!(
        "SourceProbeRequest",
        probe_request_to_pb,
        probe_request_from_pb
    );
    crosses!(
        "AcquireRequest",
        acquire_request_to_pb,
        acquire_request_from_pb
    );
    crosses!(
        "SignInStatusRequest",
        status_request_to_pb,
        status_request_from_pb
    );
    let login = |c: &Context, config: &serde_json::Value| {
        login_request_to_pb(c, config, LoginRequest::default())
    };
    let from = |m| login_request_from_pb(m).map(|(context, config, _)| (context, config));
    crosses!("LoginRequest", login, from);
}

#[test]
fn a_state_directory_that_is_no_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let context = Context {
        state_dir: Some(std::ffi::OsStr::from_bytes(b"/s/\xff").into()),
        ..context()
    };
    refused(
        probe_request_to_pb(&context, &config()),
        "SourceProbeRequest.context: SourceContext.state_dir is \"/s/\\xFF\", which is no UTF-8",
    );
}

#[test]
fn probe_crosses() {
    let skip = |sign_in_repairs| ProbeOutcome::Skip {
        reason: "no session".to_owned(),
        sign_in_repairs,
    };
    for o in [ProbeOutcome::Applies, skip(false), skip(true)] {
        let back = probe_reply_from_pb(sent(&probe_reply_to_pb(o.clone()))).expect("back");
        assert_eq!(back, o);
        assert_eq!(back, today(&o));
    }

    refused(
        probe_reply_from_pb(pb::SourceProbeReply::default()),
        "SourceProbeReply.outcome is missing",
    );
    let skip = pb::source_probe_reply::Skip {
        sign_in_repairs: Some(true),
        ..Default::default()
    };
    let without = pb::SourceProbeReply {
        outcome: Some(skip.into()),
        ..Default::default()
    };
    refused(
        probe_reply_from_pb(without),
        "SourceProbeReply.Skip.reason is missing",
    );
}

// ---- acquire ----

const NOTES: [ExpiryNote; 11] = [
    ExpiryNote::Ttl,
    ExpiryNote::JwtExp,
    ExpiryNote::NoJwtExp(NoJwtExp::NotAString),
    ExpiryNote::NoJwtExp(NoJwtExp::NotAJwt),
    ExpiryNote::NoJwtExp(NoJwtExp::TooLarge),
    ExpiryNote::NoJwtExp(NoJwtExp::NotBase64),
    ExpiryNote::NoJwtExp(NoJwtExp::NotJson),
    ExpiryNote::NoJwtExp(NoJwtExp::NoExp),
    ExpiryNote::NoJwtExp(NoJwtExp::NotAnInteger),
    ExpiryNote::NoJwtExp(NoJwtExp::Past),
    ExpiryNote::NoJwtExp(NoJwtExp::TooFar),
];

fn acquired(expiry_note: Option<ExpiryNote>, env_digest: Option<&str>) -> Material {
    Material {
        expiry_note,
        env_digest: env_digest.map(str::to_owned),
        ..material()
    }
}

fn acquired_message() -> pb::Acquired {
    acquired_to_pb(acquired(Some(ExpiryNote::Ttl), Some("d1"))).expect("out")
}

/// Material arrives whole, with where it came from.
#[test]
fn acquired_material_crosses() {
    let notes = NOTES.into_iter().map(Some).chain([None]);
    let all = notes
        .map(|note| acquired(note, Some("d1")))
        .chain([acquired(None, None), Material::default()]);
    for m in all {
        let crossed = sent(&acquire_reply_to_pb(Acquired::Material(m.clone())).expect("out"));
        hides(&crossed);
        let back = acquire_reply_from_pb(crossed).expect("back");
        hides(&back);
        let Acquired::Material(back) = back else {
            panic!("it is material");
        };
        same_material(&back, &m);
        same_material(&back, &today(&m));
    }
}

/// The debug text names the token without its value, so a reader can tell a
/// hidden token from a missing one.
#[test]
fn hidden_material_still_shows_its_names() {
    let m = acquire_reply_to_pb(Acquired::Material(material())).expect("out");
    assert!(format!("{m:?}").contains("token"));
}

/// A newer plugin can send a note that this version does not know. The note is
/// left out, and the material is still used.
#[test]
fn a_note_without_a_word_is_left_out() {
    let mut m = acquired_message();
    m.expiry_explanation = pb::ExpiryExplanation::default().into();
    let back = acquired_from_pb(sent(&m)).expect("back");
    same_material(&back, &acquired(None, Some("d1")));
}

#[test]
fn acquired_material_that_lacks_something_is_refused() {
    let noted = |note| {
        let mut m = acquired_message();
        m.expiry_explanation = pb::ExpiryExplanation {
            note: Some(note),
            ..Default::default()
        }
        .into();
        acquired_from_pb(m)
    };
    refused(
        noted(EnumValue::Known(pb::ExpiryNote::EXPIRY_NOTE_UNSPECIFIED)),
        "ExpiryExplanation.note is missing",
    );
    refused(
        noted(EnumValue::Unknown(99)),
        "ExpiryExplanation.note has the value 99, which is unknown",
    );
    let mut without = acquired_message();
    without.material = None.into();
    refused(acquired_from_pb(without), "Acquired.material is missing");
    refused(
        acquire_reply_from_pb(pb::AcquireReply::default()),
        "AcquireReply.outcome is missing",
    );
}

/// What the user has to run is a list of commands, each a list of arguments. It
/// is never a text to split.
#[test]
fn a_needed_login_crosses() {
    for (argv, reason) in [
        (
            vec![strings(&["cloud", "login", "a b", ""]), strings(&["x"])],
            Some("it expired".to_owned()),
        ),
        (vec![], None),
        (vec![], Some(String::new())),
    ] {
        let needs = Acquired::NeedsLogin { argv, reason };
        let m = sent(&acquire_reply_to_pb(needs.clone()).expect("out"));
        let back = acquire_reply_from_pb(m).expect("back");
        assert_eq!(as_json(&back), as_json(&needs));
        assert_eq!(as_json(&back), as_json(&today(&needs)));
    }
}

// ---- describe_sign_in and login ----

#[test]
fn sign_in_crosses() {
    let m = sent(&describe_sign_in_request_to_pb(&config()).expect("out"));
    let back = describe_sign_in_request_from_pb(m).expect("back");
    assert_eq!(back.to_string(), config().to_string());
    refused(
        describe_sign_in_request_from_pb(pb::DescribeSignInRequest::default()),
        "DescribeSignInRequest.config is missing",
    );
    let templated = pb::DescribeSignInRequest {
        config: template().into(),
        ..Default::default()
    };
    refused_at(
        describe_sign_in_request_from_pb(templated),
        "DescribeSignInRequest.config",
    );

    // No declaration and an empty declaration are two different answers.
    for d in [
        None,
        Some(SignInDecl::default()),
        Some(SignInDecl {
            state: strings(&["https://portal", "eu"]),
            pass_env: strings(&["HTTPS_PROXY", "CA"]),
            scopes: strings(&["2", "1"]),
        }),
    ] {
        let back = describe_sign_in_reply_from_pb(sent(&describe_sign_in_reply_to_pb(d.clone())));
        assert_eq!(back, d);
        assert_eq!(back, today(&d));
    }
}

#[test]
fn a_login_request_crosses() {
    for (reauth, rechoose) in [(false, false), (true, false), (false, true)] {
        let req = LoginRequest { reauth, rechoose };
        let m = sent(&login_request_to_pb(&context(), &config(), req).expect("out"));
        assert_eq!(m.reauth, reauth.then_some(true));
        assert_eq!(login_request_from_pb(m).expect("back").2, req);
        assert_eq!(today(&req), req);
    }
}

const FROMS: [ChoiceFrom; 6] = [
    ChoiceFrom::Declared,
    ChoiceFrom::Env,
    ChoiceFrom::Stored,
    ChoiceFrom::Only,
    ChoiceFrom::Prompt,
    ChoiceFrom::Other,
];

const SESSION_ENDS: &str = "2026-09-08T15:41:00+00:00";
const TOKEN_ENDS: &str = "2026-09-08T10:41:00+00:00";

fn report() -> SignInReport {
    let selection = |from| {
        let value = format!("{from:?}");
        // Every selection has the same id: repeated ids and their order stay.
        ("role".to_owned(), Chosen { value, from })
    };
    SignInReport {
        subject: "the portal".to_owned(),
        selections: FROMS.into_iter().map(selection).collect(),
        session_expires: Some(SESSION_ENDS.to_owned()),
        refreshable: true,
        token_expires: Some(TOKEN_ENDS.to_owned()),
    }
}

#[test]
fn a_login_reply_crosses() {
    for r in [report(), SignInReport::default()] {
        let m = sent(&login_reply_to_pb(r.clone()));
        assert_eq!(login_reply_from_pb(m).expect("back"), r);
    }
}

/// An origin that this version does not know becomes [`ChoiceFrom::Other`]. It
/// must not fail a login.
#[test]
fn a_choice_by_somebody_without_a_word_crosses() {
    let mut m = login_reply_to_pb(report());
    m.selections[0].origin = pb::ChoiceOrigin::default().into();
    let back = login_reply_from_pb(sent(&m)).expect("back");
    let first = &back.selections[0].1;
    let other = ChoiceFrom::Other;
    assert_eq!((first.value.as_str(), first.from), ("Declared", other));

    let mut m = choose_reply_to_pb(Chosen {
        value: "admin".to_owned(),
        from: ChoiceFrom::Env,
    });
    m.origin = pb::ChoiceOrigin::default().into();
    let back = choose_reply_from_pb(sent(&m)).expect("back");
    assert_eq!((back.value.as_str(), back.from), ("admin", other));
}

#[test]
fn a_login_reply_that_lacks_something_is_refused() {
    let edited = |edit: fn(&mut pb::LoginReply)| {
        let mut m = login_reply_to_pb(report());
        edit(&mut m);
        login_reply_from_pb(m)
    };
    refused(
        edited(|m| m.subject = None),
        "LoginReply.subject is missing",
    );
    refused(
        edited(|m| m.life = None.into()),
        "LoginReply.life is missing",
    );
    refused(
        edited(|m| m.selections[1].id = None),
        "LoginReply.selections[1]: LoginReply.Selection.id is missing",
    );
    refused(
        edited(|m| m.selections[1].value = None),
        "LoginReply.selections[1]: LoginReply.Selection.value is missing",
    );
    refused(
        edited(|m| m.selections[1].origin = None.into()),
        "LoginReply.selections[1]: LoginReply.Selection.origin is missing",
    );
    let from = |n: i32| {
        let mut m = login_reply_to_pb(report());
        m.selections[1].origin = pb::ChoiceOrigin {
            from: Some(EnumValue::from(n)),
            ..Default::default()
        }
        .into();
        login_reply_from_pb(m)
    };
    let at = "LoginReply.selections[1]: LoginReply.Selection.origin: ChoiceOrigin.from";
    refused(from(0), &format!("{at} is missing"));
    refused(from(9), &format!("{at} has the value 9, which is unknown"));
}

// ---- Times ----

/// The message holds a time as a whole second, not as the source's text. What
/// comes back is that second in heph's own format, without any fraction.
#[test]
fn a_time_is_the_second_it_is_in() {
    for (text, secs, back) in [
        ("1970-01-01T00:00:00Z", 0, "1970-01-01T00:00:00+00:00"),
        (
            "2026-09-08T15:41:00+00:00",
            1_788_882_060,
            "2026-09-08T15:41:00+00:00",
        ),
        (
            "2026-09-08T17:41:00.999999999+02:00",
            1_788_882_060,
            "2026-09-08T15:41:00+00:00",
        ),
        (
            "2026-09-08t15:41:00z",
            1_788_882_060,
            "2026-09-08T15:41:00+00:00",
        ),
        // A leap second counts as part of the second before it.
        (
            "2016-12-31T23:59:60Z",
            1_483_228_799,
            "2016-12-31T23:59:59+00:00",
        ),
        (
            "9999-12-31T23:59:59Z",
            253_402_300_799,
            "9999-12-31T23:59:59+00:00",
        ),
    ] {
        assert_eq!(time_to_pb(text, TOKEN_EXPIRES).expect(text), secs, "{text}");
        assert_eq!(time_from_pb(secs, TOKEN_EXPIRES).expect(text), back);
    }
}

#[test]
fn a_time_that_cannot_cross_is_refused() {
    for text in [
        "",
        "soon",
        "2026-09-08",
        "2026-09-08T15:41:00",
        "1788882060",
    ] {
        let says =
            format!("SessionLife.token_expires_at_unix_s is made from {text:?}, which is no ");
        let e = time_to_pb(text, TOKEN_EXPIRES).expect_err(text);
        assert!(format!("{e:#}").starts_with(&says), "{e:#}");
    }
    for text in ["1969-12-31T23:59:59.9Z", "1970-01-01T00:00:00+00:01"] {
        refused(
            time_to_pb(text, TOKEN_EXPIRES),
            &format!(
                "SessionLife.token_expires_at_unix_s is made from {text:?}, which is before 1970"
            ),
        );
    }
    refused(
        time_from_pb(u64::MAX, SESSION_EXPIRES),
        "SessionLife.session_expires_at_unix_s is 18446744073709551615, and no calendar has that \
         time",
    );
}

/// The user has already signed in when the times are sent, so a bad time must
/// not fail the login. The other time stays.
#[test]
fn a_time_that_cannot_cross_is_not_known_and_fails_no_login() {
    // The last one is what Go prints for a time that was never set.
    for ends in ["in 8 hours", "2026-09-08", "", "0001-01-01T00:00:00Z"] {
        let told = SignInReport {
            session_expires: Some(ends.to_owned()),
            ..report()
        };
        let known = SignInReport {
            session_expires: None,
            ..report()
        };
        let back = login_reply_from_pb(sent(&login_reply_to_pb(told)));
        assert_eq!(back.expect(ends), known, "{ends}");
    }
}

#[test]
fn the_times_of_a_session_do_not_change_places() {
    let life = Life {
        session_expires: Some(SESSION_ENDS.to_owned()),
        token_expires: None,
        refreshable: false,
    };
    let m = life_to_pb(life.clone());
    assert_eq!(m.session_expires_at_unix_s, Some(1_788_882_060));
    assert_eq!((m.token_expires_at_unix_s, m.refreshable), (None, None));
    assert_eq!(life_from_pb(sent(&m)).expect("back"), life);
}

// ---- status ----

#[test]
fn status_crosses() {
    let slot = |id: &str, declared: Option<&str>| ChoiceSlot {
        id: id.to_owned(),
        scope: "123".to_owned(),
        declared: declared.map(str::to_owned),
    };
    let full = SignInStatus {
        subject: "account 123".to_owned(),
        choices: vec![slot("role", None), slot("region", Some("eu"))],
        session: SessionStatus {
            subject: "the portal".to_owned(),
            token_expires: Some(TOKEN_ENDS.to_owned()),
            session_expires: Some(SESSION_ENDS.to_owned()),
            refreshable: true,
        },
    };
    for s in [full.clone(), SignInStatus::default()] {
        let m = sent(&status_reply_to_pb(s.clone()));
        let back = status_reply_from_pb(m).expect("back");
        assert_eq!(back, s);
        assert_eq!(back, today(&s));
    }

    let edited = |edit: fn(&mut pb::SignInStatusReply)| {
        let mut m = status_reply_to_pb(full.clone());
        edit(&mut m);
        status_reply_from_pb(m)
    };
    refused(
        edited(|m| m.subject = None),
        "SignInStatusReply.subject is missing",
    );
    refused(
        edited(|m| m.session = None),
        "SignInStatusReply.session is missing",
    );
    refused(
        edited(|m| m.life = None.into()),
        "SignInStatusReply.life is missing",
    );
    refused(
        edited(|m| m.choices[0].id = None),
        "SignInStatusReply.choices[0]: SignInStatusReply.Choice.id is missing",
    );
    refused(
        edited(|m| m.choices[0].scope = None),
        "SignInStatusReply.choices[0]: SignInStatusReply.Choice.scope is missing",
    );
}

// ---- What a source asks of heph ----

#[test]
fn surroundings_cross() {
    let m = sent(&env_request_to_pb("HOME"));
    assert_eq!(env_request_from_pb(m).expect("back"), "HOME");
    refused(
        env_request_from_pb(pb::EnvRequest::default()),
        "EnvRequest.name is missing",
    );
    // A variable that is set to an empty string is not the same as an unset one.
    for value in [Some(SECRET.to_owned()), Some(String::new()), None] {
        let m = sent(&env_reply_to_pb(value.clone()));
        hides(&m);
        assert_eq!(env_reply_from_pb(m), value);
    }

    for runner in [Some(":runner"), None] {
        let m = sent(&resolves_request_to_pb("cloud", runner));
        assert_eq!(
            resolves_request_from_pb(m).expect("back"),
            ("cloud".to_owned(), runner.map(str::to_owned))
        );
    }
    refused(
        resolves_request_from_pb(pb::ResolvesRequest::default()),
        "ResolvesRequest.program is missing",
    );
    for missing in [Some("not on PATH".to_owned()), None] {
        let m = sent(&resolves_reply_to_pb(missing.clone()));
        assert_eq!(resolves_reply_from_pb(m), missing);
    }
}

fn command() -> CommandRequest {
    let var = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    CommandRequest {
        argv: strings(&["tool", "", "a b"]),
        env: vec![var("A", ""), var("B", SECRET)],
        runner: Some(":runner".to_owned()),
        timeout: Duration::from_millis(90_001),
    }
}

/// There are two ways to run a command, and each has its own message.
#[test]
fn a_command_crosses() {
    let bare = CommandRequest {
        env: vec![],
        runner: None,
        timeout: Duration::ZERO,
        ..command()
    };
    for c in [command(), bare] {
        let m = sent(&run_command_request_to_pb(c.clone()));
        hides(&m);
        let back = run_command_request_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(back, c);
        assert_eq!(back, today(&c));

        let m = sent(&run_interactive_request_to_pb(c.clone()));
        hides(&m);
        let back = run_interactive_request_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(back, c);
    }
    refused(
        run_command_request_from_pb(pb::RunCommandRequest::default()),
        "RunCommandRequest.timeout_ms is missing",
    );
    refused(
        run_interactive_request_from_pb(pb::RunInteractiveRequest::default()),
        "RunInteractiveRequest.timeout_ms is missing",
    );
}

/// heph's type has a list that can name a variable twice, and the message has a
/// map. A process gets the same environment from both.
#[test]
fn the_last_of_a_name_holds_in_a_commands_environment() {
    let var = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let c = CommandRequest {
        env: vec![var("B", "1"), var("A", "x"), var("B", "3"), var("B", "2")],
        ..command()
    };
    let holds = vec![var("A", "x"), var("B", "2")];
    let m = sent(&run_command_request_to_pb(c.clone()));
    assert_eq!(run_command_request_from_pb(m).expect("back").env, holds);
    let m = sent(&run_interactive_request_to_pb(c.clone()));
    assert_eq!(run_interactive_request_from_pb(m).expect("back").env, holds);

    // What a process gets when it is started with the list itself.
    let mut process = std::process::Command::new("tool");
    process.envs(today(&c).env);
    let got = process.get_envs().map(|(name, value)| {
        let text = |s: &std::ffi::OsStr| s.to_str().expect("text").to_owned();
        (text(name), text(value.expect("set")))
    });
    assert_eq!(got.collect::<Vec<_>>(), holds);
}

/// heph's type holds nanoseconds and the message holds milliseconds, so the
/// timeout is rounded up.
#[test]
fn a_timeout_is_never_shorter_than_asked_for() {
    for (timeout, ms) in [
        (Duration::ZERO, 0),
        (Duration::from_nanos(1), 1),
        (Duration::from_micros(1_500), 2),
        (Duration::from_millis(2), 2),
        (Duration::MAX, u64::MAX),
    ] {
        assert_eq!(millis(timeout), ms, "{timeout:?}");
    }
}

#[test]
fn what_a_command_printed_crosses() {
    for stdout in [SECRET.as_bytes().to_vec(), vec![0xff, 0], vec![]] {
        let m = sent(&run_command_reply_to_pb(CommandOutput {
            stdout: stdout.clone(),
        }));
        hides(&m);
        let back = run_command_reply_from_pb(m).expect("back");
        hides(&back);
        assert_eq!(back.stdout, stdout);
    }
    refused(
        run_command_reply_from_pb(pb::RunCommandReply::default()),
        "RunCommandReply.stdout is missing",
    );
}

#[test]
fn how_a_command_ended_crosses() {
    let asked = Duration::from_micros(1_500);
    for e in [
        CommandExit::Code(0),
        CommandExit::Code(-1),
        CommandExit::Signal(2),
        // The time comes back exact, because it is taken from the request.
        CommandExit::TimedOut(asked),
    ] {
        let m = sent(&run_interactive_reply_to_pb(e));
        let back = run_interactive_reply_from_pb(m, asked).expect("back");
        assert_eq!(back, e);
        assert_eq!(back, today(&e));
    }
    refused(
        run_interactive_reply_from_pb(pb::RunInteractiveReply::default(), asked),
        "RunInteractiveReply.end is missing",
    );
    let without = pb::RunInteractiveReply {
        end: Some(pb::ExitStatus::default().into()),
        ..Default::default()
    };
    refused(
        run_interactive_reply_from_pb(without, asked),
        "ExitStatus.status is missing",
    );
}

/// Each option is a value of its own, whatever characters are in it.
#[test]
fn a_choice_crosses() {
    let req = ChoiceRequest {
        id: "role".to_owned(),
        scope: "123".to_owned(),
        subject: "account 123".to_owned(),
        options: strings(&["b, c", "a\n", "b"]),
        hint: Some("set `role`".to_owned()),
    };
    let bare = ChoiceRequest {
        hint: None,
        ..req.clone()
    };
    for r in [req.clone(), bare] {
        let back = choose_request_from_pb(sent(&choose_request_to_pb(r.clone()))).expect("back");
        assert_eq!(back, r);
        assert_eq!(back, today(&r));
    }
    let edited = |edit: fn(&mut pb::ChooseRequest)| {
        let mut m = choose_request_to_pb(req.clone());
        edit(&mut m);
        choose_request_from_pb(m)
    };
    refused(edited(|m| m.id = None), "ChooseRequest.id is missing");
    refused(edited(|m| m.scope = None), "ChooseRequest.scope is missing");
    refused(
        edited(|m| m.subject = None),
        "ChooseRequest.subject is missing",
    );

    for from in FROMS {
        let chosen = Chosen {
            value: "b, c".to_owned(),
            from,
        };
        let m = sent(&choose_reply_to_pb(chosen.clone()));
        assert_eq!(choose_reply_from_pb(m).expect("back"), chosen);
    }
    let edited = |edit: fn(&mut pb::ChooseReply)| {
        let mut m = choose_reply_to_pb(Chosen {
            value: "b".to_owned(),
            from: ChoiceFrom::Only,
        });
        edit(&mut m);
        choose_reply_from_pb(m)
    };
    refused(edited(|m| m.value = None), "ChooseReply.value is missing");
    refused(
        edited(|m| m.origin = None.into()),
        "ChooseReply.origin is missing",
    );

    let m = sent(&choice_request_to_pb("role", "123"));
    assert_eq!(
        choice_request_from_pb(m).expect("back"),
        ("role".to_owned(), "123".to_owned())
    );
    let mut without = choice_request_to_pb("role", "123");
    without.scope = None;
    refused(
        choice_request_from_pb(without),
        "ChoiceRequest.scope is missing",
    );
    refused(
        choice_request_from_pb(pb::ChoiceRequest::default()),
        "ChoiceRequest.id is missing",
    );
    for value in [Some("admin".to_owned()), None] {
        let m = sent(&choice_reply_to_pb(value.clone()));
        assert_eq!(choice_reply_from_pb(m), value);
    }
}

#[test]
fn state_crosses() {
    let path = "session/cache/token.json";
    let m = sent(&state_read_request_to_pb(path));
    assert_eq!(state_read_request_from_pb(m).expect("back"), path);
    let m = sent(&state_remove_request_to_pb(path));
    assert_eq!(state_remove_request_from_pb(m).expect("back"), path);

    // An empty file is not the same as no file.
    let secret = SECRET.as_bytes().to_vec();
    for content in [Some(secret.clone()), Some(vec![]), Some(vec![0xff]), None] {
        let m = sent(&state_read_reply_to_pb(content.clone()));
        hides(&m);
        assert_eq!(state_read_reply_from_pb(m), content);
    }
    for content in [secret, vec![]] {
        let m = sent(&state_write_request_to_pb(path, &content));
        hides(&m);
        let back = state_write_request_from_pb(m).expect("back");
        assert_eq!(back, (path.to_owned(), content));
    }

    refused(
        state_read_request_from_pb(pb::StateReadRequest::default()),
        "StateReadRequest.path is missing",
    );
    refused(
        state_remove_request_from_pb(pb::StateRemoveRequest::default()),
        "StateRemoveRequest.path is missing",
    );
    let without = |edit: fn(&mut pb::StateWriteRequest)| {
        let mut m = state_write_request_to_pb(path, SECRET.as_bytes());
        edit(&mut m);
        state_write_request_from_pb(m)
    };
    refused(
        without(|m| m.path = None),
        "StateWriteRequest.path is missing",
    );
    refused(
        without(|m| m.content = None),
        "StateWriteRequest.content is missing",
    );
}
