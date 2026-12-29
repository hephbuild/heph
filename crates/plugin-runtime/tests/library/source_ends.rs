//! How a call of a plugin's credential source ends when it doesn't end well.

use super::logins::all_questions;
use super::sources::{Answers, Heph, ends_in, gone, questions, source_of};
use super::*;
use hbuiltins::pluginstatictarget::Target;
use hengine::engine::credential::{Chain, SourceLogin, parse_for_fetch};
use hengine::engine::driver_managed::ManagedDriver;
use hengine::engine::fault_provider::{FaultProvider, Faults};
use hengine::engine::request_state::RequestState;
use hengine::engine::sign_in_fixture::ScriptedTerminal;
use hplugin::credential::source::{CredentialSource, LoginRequest};
use hplugin_exec::pluginexec::Driver as Bash;
use serde_json::{Value as Json, json};
use std::collections::HashMap;

/// Every op, and what heph calls it in an error. The first two have nothing to ask.
const OPS: [(&str, Option<&str>); 6] = [
    ("yields", None),
    ("sign_in", None),
    ("probe", Some("probe")),
    ("acquire", Some("acquire")),
    ("login", Some("login")),
    ("sign_in_status", Some("sign-in status")),
];

/// The answer of `op`, which does what `told` says, as its `Debug`.
async fn asked(
    source: &dyn CredentialSource,
    heph: &Heph,
    op: &str,
    told: &Json,
) -> anyhow::Result<String> {
    let sign_in = source.sign_in().expect("a sign-in");
    let wanted = LoginRequest::default();
    let answer = async {
        Ok(match op {
            "yields" => format!("{:?}", source.yields(told, &[]).await?),
            "sign_in" => format!("{:?}", source.sign_in_decl(told).await?),
            "probe" => format!("{:?}", source.probe(heph, told).await?),
            "acquire" => format!("{:?}", source.acquire(heph, told).await?),
            "login" => format!("{:?}", sign_in.login(heph, told, wanted).await?),
            "sign_in_status" => format!("{:?}", sign_in.status(heph, told).await?),
            other => anyhow::bail!("no op {other}"),
        })
    };
    let answer = tokio::time::timeout(LONG, answer).await;
    answer.expect("it ends")
}

/// The questions that a source has during `op`.
fn questions_of(op: &str) -> Vec<Json> {
    match op {
        "login" => all_questions().map(|(question, ..)| question).collect(),
        _ => questions().map(|(question, ..)| question).into(),
    }
}

/// heph asks an error what it is. That stays so when the text around it is more than an error may
/// have, and is cut.
#[tokio::test]
async fn a_sources_failure_keeps_its_type_in_every_op() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    for (op, during) in OPS {
        for long in [false, true] {
            let fails = json!({"do": "fails", "long": long});
            let why = asked(&*source, &heph, op, &fails).await;
            let why = why.expect_err(op);
            assert_eq!(process_exit(&why), Some(Exit::Code(3)), "{op}");
            let said = format!("{why:#}");
            assert!(said.len() < 1 << 20, "{op}: {}", said.len());
            let of = "credential source `signs_in.does` during";
            let begins = during.is_none_or(|op| said.starts_with(&format!("{of} {op}: ")));
            assert!(begins, "{}", &why);

            let points = json!({"do": "points", "long": long});
            let why = asked(&*source, &heph, op, &points).await;
            let why = why.expect_err(op);
            let said = find_diagnostic(&why).expect(op);
            assert_eq!(said.message, "no such account", "{op}");
            assert_eq!(said.plugin.as_deref(), Some("signs_in"), "{op}");
            let stage = match during {
                Some(_) => Stage::Run,
                None => Stage::Parse,
            };
            assert_eq!(said.stage, stage, "{op}");
        }
    }
}

#[tokio::test]
async fn a_sources_panic_says_whose_it_is_and_in_which_op() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    for (op, _) in OPS {
        let why = asked(&*source, &heph, op, &json!({"do": "panics"})).await;
        let why = format!("{:#}", why.expect_err(op));
        let of = "plugin `signs_in` panicked in credential source `signs_in.does`";
        assert!(why.contains(of), "{why}");
        assert!(why.contains(&format!("during {op}")), "{why}");
        assert!(why.contains("a panic in a source"), "{why}");
        // It is asked again like any other.
        let again = asked(&*source, &heph, op, &json!({})).await;
        again.expect(op);
    }
}

/// What no message can hold is the plugin's failure, which names the part, and not a wrong answer.
#[tokio::test]
async fn an_answer_that_cannot_be_sent_is_a_failure() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    let why = asked(&*source, &heph, "acquire", &json!({"path": "no text"})).await;
    let said = format!("{:#}", why.expect_err("acquire"));
    let said = without_guest("signs_in", &said);
    let of = "credential source `signs_in.does` during acquire: Acquired.material";
    assert!(said.starts_with(of), "{said}");
    let again = asked(&*source, &heph, "acquire", &json!({})).await;
    again.expect("acquire");
}

/// Who has signed in is signed in. heph shows the end as not known, and the log says why.
#[tokio::test]
async fn an_end_that_is_no_time_fails_no_login() {
    listen();
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    let sign_in = source.sign_in().expect("a sign-in");
    let told = json!({"ends": "tomorrow"});
    let report = sign_in.login(&heph, &told, LoginRequest::default()).await;
    assert_eq!(report.expect("a report").session_expires, None);
    let logged = lines("plugin_abi::convert::credential::source");
    let warned = logged
        .iter()
        .any(|(_, _, line)| line.contains("\"tomorrow\""));
    assert!(warned, "{logged:?}");
}

/// A request that is cancelled in heph's work for a source is no failure of anybody's, in whichever op.
#[tokio::test]
async fn a_question_that_is_cancelled_cancels_its_call() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Stops));
    for (op, _) in OPS.into_iter().filter(|(_, during)| during.is_some()) {
        for question in questions_of(op) {
            let told = json!({"asks": [question]});
            let why = asked(&*source, &heph, op, &told).await;
            let why = why.expect_err(op);
            assert!(is_cancelled(&why), "{op} {question}: {why:#}");
        }
    }
}

/// Only heph's own cancel is one. Of a source that says so by itself, also after heph has answered it
/// well or it has let go of a question, somebody has to read what is wrong.
#[tokio::test]
async fn a_source_that_only_says_it_was_cancelled_has_failed() {
    for (answers, asks) in [
        (Answers::Well, json!([])),
        (Answers::Well, json!([["choice", "role", "s"]])),
        (Answers::Never, json!([["gives_up_on", "tool"]])),
        (Answers::Fails, json!([["state_read", "a"]])),
    ] {
        let (source, heph) = (source_of("signs_in"), Heph::new(answers));
        for (op, _) in OPS {
            let told = json!({"asks": asks, "ignores": true, "do": "says_cancelled"});
            let why = asked(&*source, &heph, op, &told).await;
            let why = why.expect_err(op);
            assert!(!is_cancelled(&why), "{op} {asks}: {why:#}");
            let said = format!("{why:#}");
            assert!(said.contains("it says that it was cancelled"), "{said}");
        }
    }
}

/// heph cancels a call of a source by dropping it. The source's own work ends with that.
#[tokio::test]
async fn a_source_that_is_dropped_ends_in_every_op() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    for (op, _) in OPS {
        let dirs = [(); 2].map(|()| tempfile::tempdir().expect("a directory"));
        let [begins, ends] = dirs.each_ref().map(ends_in);
        let told = json!({"do": "waits", "begins": begins, "file": ends});
        tokio::select! {
            answer = asked(&*source, &heph, op, &told) => panic!("{op}: {answer:?}"),
            () = gone(&begins) => {}
        }
        gone(&ends).await;
    }
}

/// A lookup is the only thing of a call that a source can keep, and heph's environment has secrets. As a
/// lookup has no word for a refusal, a variable reads as unset.
#[tokio::test]
async fn a_variable_is_unset_once_the_call_has_ended() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    let there = format!("Some({SECRET:?})");
    for (op, _) in OPS.into_iter().filter(|(_, during)| during.is_some()) {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().expect("a directory");
            let ended = ends_in(&dir);
            let asks = json!([["keeps_env"], ["kept_env", "TOKEN"]]);
            // `acquire` says what it heard in why it needs a login: a credential hides it.
            let mut keeps = json!({"asks": asks, "file": ended, "needs_login": "tool"});
            if dropped {
                // The last question says that it has kept the lookup.
                keeps["asks"] = json!([["keeps_env"], ["run_command", "tool"]]);
                let heph = Heph::new(Answers::Never);
                tokio::select! {
                    answer = asked(&*source, &heph, op, &keeps) => panic!("{op}: {answer:?}"),
                    asked = tokio::time::timeout(LONG, heph.is_asked()) => asked.expect("a question"),
                }
            } else {
                let answer = asked(&*source, &heph, op, &keeps).await.expect(op);
                // Its answer is there as a `Debug`.
                assert!(
                    answer.contains(&there.escape_debug().to_string()),
                    "{op}: {answer}"
                );
            }
            gone(&ended).await;
            // This call has the variable, and what the other one kept does not get it.
            let asks = json!([["kept_env", "TOKEN"], ["env", "TOKEN"]]);
            let asks = json!({"asks": asks, "needs_login": "tool"});
            let answer = asked(&*source, &heph, op, &asks).await.expect(op);
            let wanted = format!("None\n{there}").escape_debug().to_string();
            assert!(
                answer.contains(&wanted),
                "{op}, dropped: {dropped}: {answer}"
            );
        }
    }
}

/// The questions of `op`, with a secret wherever one may have it.
fn secret_questions(op: &str) -> Vec<Json> {
    let mut all = questions_of(op);
    all.extend([
        json!(["env", "TOKEN"]),
        json!(["env_elsewhere", "TOKEN"]),
        json!(["run_command", "tool", null, SECRET]),
        json!(["run_command", "tool", "//r", SECRET]),
        json!(["state_read", "session"]),
        json!(["state_write", "session", SECRET]),
    ]);
    if op == "login" {
        all.push(json!(["run_interactive", "tool", null, SECRET]));
    }
    all
}

/// Every op and question, for every way in which it can end. What a source itself says of a secret is
/// its own, so this one says nothing.
#[tokio::test]
async fn a_sources_secrets_are_in_no_error_no_log_and_no_debug_output() {
    listen();
    let source = source_of("signs_in");
    let told = |more: Json| {
        let secrets = json!({"token": SECRET, "password": SECRET, "refresh_token": SECRET});
        let mut told = json!({"quiet": true, "fields": secrets});
        let more = more.as_object().expect("an object").clone();
        told.as_object_mut().expect("an object").extend(more);
        told
    };
    let ways = [
        (Answers::Well, true),
        (Answers::Fails, false),
        (Answers::Stops, false),
        (Answers::Refuses, false),
    ];
    for (answers, well) in ways {
        let heph = Heph::new(answers);
        for (op, _) in OPS.into_iter().filter(|(_, during)| during.is_some()) {
            for question in secret_questions(op) {
                let env = question[0] == "env" || question[0] == "env_elsewhere";
                let answer = asked(&*source, &heph, op, &told(json!({"asks": [question]}))).await;
                // Only a variable is there however heph answers the rest.
                match answer {
                    Ok(answer) if well || env => hides(&answer),
                    Err(why) if !well && !env => error_hides(&why),
                    other => panic!("{op} {question}: {other:?}"),
                }
                for goes in ["fails", "points", "panics"] {
                    let told = told(json!({"asks": [question], "do": goes}));
                    let why = asked(&*source, &heph, op, &told).await;
                    error_hides(&why.expect_err(op));
                }
            }
        }
    }

    // What a source has in its hand when heph asks it nothing more, and when no message can hold it.
    let heph = Heph::new(Answers::Well);
    let reads = json!([["run_command", "tool"], ["state_read", "session"]]);
    let answer = json!({"asks": reads, "needs_login": "tool"});
    let answer = asked(&*source, &heph, "acquire", &told(answer)).await;
    hides(&answer.expect("nobody is signed in"));
    for (op, more) in [
        ("acquire", json!({"asks": reads, "path": "no text"})),
        // The error of a text that is none has all of it.
        ("acquire", json!({"asks": [["run_command", "binary"]]})),
    ] {
        let why = asked(&*source, &heph, op, &told(more)).await;
        error_hides(&why.expect_err(op));
    }
    for (op, _) in OPS {
        let dirs = [(); 2].map(|()| tempfile::tempdir().expect("a directory"));
        let [begins, ends] = dirs.each_ref().map(ends_in);
        let told = told(json!({"asks": reads, "do": "waits", "begins": begins, "file": ends}));
        tokio::select! {
            answer = asked(&*source, &heph, op, &told) => panic!("{op}: {answer:?}"),
            () = gone(&begins) => {}
        }
        gone(&ends).await;
    }

    let logged = lines("host_fixture::source");
    for says in [
        "runs a command",
        "command has ended",
        "obtained a credential",
    ] {
        let says = logged.iter().find(|(_, _, line)| line.contains(says));
        assert!(says.is_some(), "{logged:?}");
    }
    log_hides();
}

/// The other way round: a source is told why heph has no answer, which can be another plugin's words. It
/// goes on and says what it heard, in every op and for each question.
#[tokio::test]
async fn a_source_does_not_hear_a_secret_in_why_heph_has_no_answer() {
    // Not that of the other tests, which are of a source that has it.
    const OF_ANOTHER: &str = "sources-secret-0123456789";
    logs::add_log_redaction("sources", [OF_ANOTHER]);
    let quotes = Answers::Quotes("no access to /etc/x with sources-secret-0123456789!");
    let (source, heph) = (source_of("signs_in"), Heph::new(quotes));
    let mut leaks = Vec::new();
    for (op, _) in OPS.into_iter().filter(|(_, during)| during.is_some()) {
        for question in questions_of(op) {
            // `acquire` says it in why it needs a login: a credential hides it.
            let told = json!({"asks": [question], "ignores": true, "needs_login": "tool"});
            let heard = asked(&*source, &heph, op, &told).await.expect(op);
            assert_eq!(heph.was_asked().len(), 1, "{op} {question}");
            if heard.contains(OF_ANOTHER) {
                leaks.push(format!("{op} {question}"));
                continue;
            }
            let rest = "no access to /etc/x with [redacted]!";
            assert!(heard.contains(rest), "{op} {question}: {heard}");
        }
    }
    assert!(leaks.is_empty(), "{} hear it: {leaks:?}", leaks.len());
}

/// Every question in every op, on heph's only thread and the plugin's only free one: first one after
/// the other, then all of them at once.
#[tokio::test]
async fn a_source_that_asks_heph_does_not_deadlock() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    let alone = asked(&*source, &heph, "acquire", &json!({"alone": true})).await;
    alone.expect("the plugin has one thread left");
    let asks = |op| {
        let mut asks = questions_of(op);
        // The free thread waits for this one inside its poll.
        asks.push(json!(["env_elsewhere", "TOKEN"]));
        asks
    };
    let ops = || OPS.into_iter().filter(|(_, during)| during.is_some());
    for (op, _) in ops() {
        let told = json!({"asks": asks(op)});
        asked(&*source, &heph, op, &told).await.expect(op);
    }
    let at_once = std::iter::repeat_with(ops).take(8).flatten();
    let at_once = at_once.map(|(op, _)| {
        let told = json!({"asks": asks(op), "at_once": true});
        let (source, heph) = (&*source, &heph);
        async move { asked(source, heph, op, &told).await }
    });
    let answers = futures::future::try_join_all(at_once).await;
    assert_eq!(answers.expect("the answers").len(), 8 * ops().count());
}

fn value(json: &Json) -> Value {
    match json {
        Json::Object(entries) => {
            let entries = entries.iter().map(|(k, v)| (k.clone(), value(v)));
            Value::Map(entries.collect())
        }
        Json::Array(all) => Value::List(all.iter().map(value).collect()),
        Json::String(text) => Value::String(text.clone()),
        Json::Bool(is) => Value::Bool(*is),
        Json::Null | Json::Number(_) => Value::Null(),
    }
}

/// heph itself, with one credential, `//auth:c`, that the fixture's source obtains as `told`, and a
/// target that has it, `//x:uses`.
fn engine(home: &Path, told: &Json) -> Arc<Engine> {
    let mut engine = Engine::new(Config::for_tests(home)).expect("an engine");
    let loaded = load(&library(), &given("signs_in", home), Handle::current());
    let sources = loaded.expect("a plugin").sources;
    let signs_in = |_: &PluginInit| {
        Ok(PluginParts {
            sources,
            ..PluginParts::default()
        })
    };
    let added = engine.register_plugin("signs_in", signs_in);
    added.expect("the source");
    let source = json!([{"kind": "signs_in.does", "config": told}]);
    let credential = Target {
        addr: "//auth:c".to_owned(),
        driver: "auth.credential".to_owned(),
        raw_config: HashMap::from([
            ("sources".to_owned(), value(&source)),
            (
                "present".to_owned(),
                value(&json!({"env": {"T": "${file:key}"}})),
            ),
        ]),
        ..Target::default()
    };
    let uses = Target {
        addr: "//x:uses".to_owned(),
        driver: "bash".to_owned(),
        run: Some("true".to_owned()),
        raw_config: HashMap::from([("credentials".to_owned(), value(&json!(["//auth:c"])))]),
        ..Target::default()
    };
    let bash = |_: &PluginInit| -> Box<dyn ManagedDriver> { Box::new(Bash::new_bash()) };
    let added = engine.register_managed_driver(bash);
    added.expect("the target's driver");
    let x = |_: &PluginInit| {
        let targets = FaultProvider::new(vec![credential, uses], Faults::default())?;
        Ok(PluginParts {
            provider: Some(Box::new(targets)),
            ..PluginParts::default()
        })
    };
    engine.register_plugin("x", x).expect("the credential");
    Arc::new(engine)
}

/// `heph auth login` of `//auth:c`.
async fn signs_in(engine: &Arc<Engine>, state: &Arc<RequestState>) -> anyhow::Result<SourceLogin> {
    let addr = parse_addr("//auth:c")?;
    let spec = engine.clone().get_spec(state.clone(), &addr).await?;
    let def = parse_for_fetch(&spec)?;
    let (terminal, reauth) = (ScriptedTerminal::none(), true);
    let wanted = LoginRequest {
        reauth,
        ..LoginRequest::default()
    };
    let login = engine.run_source_login(state, &addr, &def, 0, wanted, &terminal);
    login.await
}

/// A command prints the credential, also where it says what went wrong, and fails; or its source does.
/// What heph tells of it, to the terminal, `--json` and a session, is an event or a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_sources_secrets_are_in_no_event_and_no_recorded_failure() {
    listen();
    // The config may be shown, so the script has the secret in two parts.
    let (one, two) = SECRET.split_at(5);
    let says = format!("s={one}; s=${{s}}{two}; echo $s; echo refused: $s >&2");
    for (script, goes) in [
        (format!("{says}; exit 3"), json!(null)),
        (format!("{says}; kill -9 $$"), json!(null)),
        (says.clone(), json!("fails")),
        (says.clone(), json!("points")),
        (says, json!("panics")),
    ] {
        for op in ["acquire", "login"] {
            let home = hcore::fsutil::tempdir().expect("heph's home");
            let asks = json!([["run_command", {"sh": script}]]);
            let mut told = json!({"asks": asks, "applies": true, "yields": ["key"]});
            told["do"] = goes.clone();
            if op == "login" {
                told["state"] = json!(["portal"]);
            }
            let engine = engine(home.path(), &told);
            let (events, mut told) = tokio::sync::mpsc::unbounded_channel();
            let state = engine.new_state_with_events(true, Some(events));
            let why = if op == "login" {
                let why = signs_in(&engine, &state).await;
                why.map(|_| ()).expect_err("no login")
            } else {
                let uses = parse_addr("//x:uses").expect("an address");
                let all = ResultOptions::default();
                let run = Arc::clone(&engine);
                let run = run.result_addr(state.clone(), &uses, OutputMatcher::All, &all);
                run.await.map(|_| ()).expect_err("no credential")
            };
            error_hides(&why);
            let mut shown = format!("{why:#}");

            let failures = state.take_failures();
            assert_eq!(failures.is_empty(), op == "login", "{op}: {shown}");
            for failed in failures {
                hides(&format!("{failed:?}"));
                shown += &serde_json::to_string(&*failed.record).expect("a record");
            }
            drop((state, engine));
            let mut count = 0;
            while let Ok(event) = told.try_recv() {
                hides(&format!("{event:?}"));
                shown += &serde_json::to_string(&event).expect("an event");
                count += 1;
            }
            assert!(count > 0 || op == "login", "{op}");
            hides(&shown);
            // What the command said is there, but for the secret.
            let said = shown.contains("refused:");
            assert!(said || !goes.is_null(), "{op}: {shown}");
        }
    }
    log_hides();
}

/// What a source runs is a process of heph's, which nobody else would end: it goes with the call that
/// wanted it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sources_process_ends_with_the_call() {
    let addr = parse_addr("//auth:c").expect("an address");
    for op in ["acquire", "login"] {
        let home = hcore::fsutil::tempdir().expect("heph's home");
        let file = home.path().join("process");
        std::fs::write(&file, "").expect("a file");
        let script = format!("echo $$ > '{}'; exec /bin/sleep 600", file.display());
        let asks = json!([["run_command", {"sh": script}]]);
        let mut told = json!({"asks": asks, "applies": true, "yields": ["key"]});
        if op == "login" {
            told["state"] = json!(["portal"]);
        }
        let engine = engine(home.path(), &told);
        let state = engine.new_state();
        let request = state.clone();
        let addr = addr.clone();
        let call = tokio::spawn(async move {
            let state = request;
            if op == "acquire" {
                let chain = Chain::root();
                let got = engine.acquire_credential(&state, &addr, &chain).await;
                return got.map(|_| "a credential");
            }
            Ok(match signs_in(&engine, &state).await? {
                SourceLogin::Applies => "no login",
                SourceLogin::SignedIn { .. } => "a login",
            })
        });
        let begins = async {
            loop {
                let pid = std::fs::read_to_string(&file).expect("the file");
                if let Some(pid) = pid.strip_suffix('\n') {
                    return pid.parse::<i32>().expect("a process");
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let pid = tokio::time::timeout(LONG, begins).await;
        let Ok(pid) = pid else {
            panic!("no process of {op}; it has ended: {}", call.is_finished());
        };
        if op == "login" {
            // On macOS a login has its thread while a command of it runs, and can't be dropped
            // meanwhile. It ends with its request, as at a Ctrl-C.
            state.ctoken().cancel();
            let ended = tokio::time::timeout(LONG, call).await;
            let ended = ended.expect("it ends").expect("no panic");
            let why = ended.expect_err("no login");
            assert!(is_cancelled(&why), "{why:#}");
        } else {
            call.abort();
        }
        // SAFETY: signal 0 only asks whether there is such a process.
        let runs = || unsafe { libc::kill(pid, 0) } == 0;
        let ends = async {
            while runs() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ends = tokio::time::timeout(LONG, ends).await;
        assert!(ends.is_ok(), "{op}'s process still runs");
    }
}
