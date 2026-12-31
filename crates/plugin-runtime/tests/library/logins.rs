//! A plugin's credential source that signs in: `heph auth login` and `heph auth status`.

use super::sources::{Answers, Heph, ends_in, gone, questions, source_of};
use super::*;
use hplugin::credential::source::{
    ChoiceFrom, ChoiceRequest, ChoiceSlot, Chosen, CommandExit, CommandRequest, CredentialSource,
    HostRefusal, LoginContext, LoginRequest, SessionStatus, SignIn, SignInDecl, SignInReport,
    SignInStatus,
};
use serde_json::{Value as Json, json};

#[async_trait::async_trait]
impl LoginContext for Heph {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        hides(&format!("{req:?}"));
        let CommandRequest {
            argv,
            env,
            runner,
            timeout,
        } = req;
        self.asked(format!("shows {argv:?} {env:?} {runner:?} {timeout:?}"))
            .await?;
        Ok(match argv.first().map(String::as_str) {
            Some("killed") => CommandExit::Signal(9),
            Some("slow") => CommandExit::TimedOut(timeout),
            Some("refused") => CommandExit::Code(3),
            _ => CommandExit::Code(0),
        })
    }

    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        self.asked(format!("{req:?}")).await?;
        Ok(Chosen {
            value: req.options.last().expect("an option").clone(),
            from: ChoiceFrom::Stored,
        })
    }
}

/// The questions that only a login can ask. [`questions`] has the others.
fn login_questions() -> [(Json, String, &'static str); 6] {
    let q = |asks: Json, heph: String, answer| (asks, heph, answer);
    let shows = |tool, runner| format!(r#"shows ["{tool}", "--now"] [("K", "v")] {runner} 1.5s"#);
    let choice = |hint: Option<&str>| {
        let choice = ChoiceRequest {
            id: "role".to_owned(),
            scope: "s".to_owned(),
            subject: "the account".to_owned(),
            options: vec!["ops".to_owned(), "dév".to_owned()],
            hint: hint.map(str::to_owned),
        };
        format!("{choice:?}")
    };
    let chosen = r#"Chosen { value: "dév", from: Stored }"#;
    [
        q(
            json!(["run_interactive", "tool", "//r"]),
            shows("tool", r#"Some("//r")"#),
            "Code(0)",
        ),
        q(
            json!(["run_interactive", "refused"]),
            shows("refused", "None"),
            "Code(3)",
        ),
        q(
            json!(["run_interactive", "killed"]),
            shows("killed", "None"),
            "Signal(9)",
        ),
        q(
            json!(["run_interactive", "slow"]),
            shows("slow", "None"),
            "TimedOut(1.5s)",
        ),
        q(json!(["choose", "role", "s"]), choice(None), chosen),
        q(
            json!(["choose", "role", "s", "a key"]),
            choice(Some("a key")),
            chosen,
        ),
    ]
}

pub(super) fn all_questions() -> impl Iterator<Item = (Json, String, &'static str)> {
    questions().into_iter().chain(login_questions())
}

/// Signs in within [`LONG`].
async fn login(
    source: &dyn CredentialSource,
    heph: &Heph,
    told: &Json,
) -> anyhow::Result<SignInReport> {
    let login = sign_in(source).login(heph, told, LoginRequest::default());
    tokio::time::timeout(LONG, login).await.expect("it ends")
}

fn sign_in(source: &dyn CredentialSource) -> &dyn SignIn {
    source.sign_in().expect("a sign-in")
}

/// The config of a source decides whether it signs in, and what it keeps for that.
#[tokio::test]
async fn a_source_says_what_its_sign_in_keeps() {
    let source = source_of("signs_in");
    let told = json!({"state": ["the portal"]});
    let keeps = SignInDecl {
        state: vec!["the portal".to_owned(), String::new()],
        pass_env: vec!["HTTPS_PROXY".to_owned()],
        scopes: vec!["s".to_owned()],
    };
    let decl = source.sign_in_decl(&told).await.expect("an answer");
    assert_eq!(decl.as_ref(), Some(&keeps));
    let decl = sign_in(&*source).decl(&told).await;
    assert_eq!(decl.expect("an answer"), keeps);

    let decl = source.sign_in_decl(&json!({})).await;
    assert_eq!(decl.expect("an answer"), None);
    let why = sign_in(&*source).decl(&json!({})).await;
    let why = why.expect_err("nobody asks it then").to_string();
    let said = "credential source `signs_in.does` doesn't sign in for this config";
    assert_eq!(why, said);

    let points = json!({"state": ["the portal"], "do": "points"});
    let why = source.sign_in_decl(&points).await;
    let why = why.expect_err("a bad config");
    let said = find_diagnostic(&why).expect("a diagnostic");
    assert_eq!(said.stage, Stage::Parse);
    assert_eq!(said.message, "no such account");
    assert_eq!(said.plugin.as_deref(), Some("signs_in"));
}

/// What `heph auth login` shows and keeps, and what `heph auth status` reads.
#[tokio::test]
async fn a_source_signs_in_and_says_so() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    let (asks, ..) = &questions()[4];
    let told = json!({"asks": [["state_dir"], asks]});
    let ends = "2026-09-08T15:41:00+00:00";
    for (reauth, rechoose) in [(false, false), (true, false), (false, true)] {
        let wanted = LoginRequest { reauth, rechoose };
        let report = sign_in(&*source).login(&heph, &told, wanted).await;
        let chosen = |id: &str, value: bool, from| {
            let value = value.to_string();
            (id.to_owned(), Chosen { value, from })
        };
        let expected = SignInReport {
            subject: "Some(\"/state/x\")\nNone".to_owned(),
            selections: vec![
                chosen("reauth", reauth, ChoiceFrom::Declared),
                // The report has this choice, although heph does not know where it comes from.
                chosen("rechoose", rechoose, ChoiceFrom::Other),
            ],
            session_expires: Some(ends.to_owned()),
            refreshable: true,
            token_expires: None,
        };
        assert_eq!(report.expect("a report"), expected);
    }

    let status = sign_in(&*source).status(&heph, &told).await;
    let expected = SignInStatus {
        subject: "Some(\"/state/x\")\nNone".to_owned(),
        choices: vec![ChoiceSlot {
            id: "role".to_owned(),
            scope: "s".to_owned(),
            declared: Some("ops".to_owned()),
        }],
        session: SessionStatus {
            subject: "the portal".to_owned(),
            token_expires: Some(ends.to_owned()),
            session_expires: None,
            refreshable: false,
        },
    };
    assert_eq!(status.expect("a status"), expected);
}

/// A login can ask every question that a source can, and two more: for the terminal and for a choice.
#[tokio::test]
async fn a_login_asks_heph_and_has_its_answer() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Well));
    for (question, asked, answer) in all_questions() {
        let told = json!({"asks": [question]});
        let report = login(&*source, &heph, &told).await.expect("a report");
        assert_eq!(report.subject, answer, "{question}");
        assert_eq!(heph.was_asked(), [asked], "{question}");
    }
}

/// The login fails with heph's own error, whatever the source does with it. The other calls do the same.
#[tokio::test]
async fn a_refusal_ends_a_login() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Refuses));
    let dir = tempfile::tempdir().expect("a directory");
    for (question, ..) in all_questions() {
        let file = ends_in(&dir);
        let told = json!({"asks": [question], "ignores": true, "file": file, "do": "waits"});
        let why = login(&*source, &heph, &told).await.expect_err("a refusal");
        let refusal = why.chain().find_map(|why| why.downcast_ref());
        let reason = "not this one".to_owned();
        assert_eq!(refusal, Some(&HostRefusal::State { reason }), "{why:#}");
        let said = "credential source `signs_in.does` during login: not this one";
        assert_eq!(format!("{why:#}"), said);
        assert!(find_diagnostic(&why).is_none());
        gone(&file).await;
        assert_eq!(heph.open(), 0);
    }
}

/// When the user presses Ctrl-C in a sign-in command, the login is cancelled. It is not a failure.
#[tokio::test]
async fn a_login_that_the_user_stops_is_cancelled() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Stops));
    for (question, ..) in login_questions() {
        let told = json!({"asks": [question]});
        let why = login(&*source, &heph, &told).await.expect_err("it ends");
        assert!(is_cancelled(&why), "{question}: {why:#}");
    }
}

/// The user gets the terminal back when nobody waits for the login.
#[tokio::test]
async fn a_login_that_is_dropped_ends_what_it_asked_for() {
    let (source, heph) = (source_of("signs_in"), Heph::new(Answers::Never));
    let dir = tempfile::tempdir().expect("a directory");
    for (question, ..) in login_questions() {
        let file = ends_in(&dir);
        let told = json!({"asks": [question], "file": file});
        tokio::select! {
            answer = login(&*source, &heph, &told) => panic!("{question} has an answer: {answer:?}"),
            asked = tokio::time::timeout(LONG, heph.is_asked()) => asked.expect("a question"),
        }
        assert_eq!(heph.open(), 0, "{question}");
        gone(&file).await;
    }
}
