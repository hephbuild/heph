//! A plugin's credential presenter: how it shapes a credential for a tool.

use super::*;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hplugin::credential::{
    CheckRequest, ConfigSection, CredentialPresenter, EnvName, HelperCall, ListenerHandle,
    Material, MergePart, MergeRequest, PresentRequest, PresenterDecl, RespondRequest, ServeRequest,
};
use hplugin::function::{
    FnArgs, FnCallContext, FnOutcome, FunctionRegistry, FunctionSlot, PluginFn, PluginFnDef,
};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

pub(super) const OPS: [&str; 7] = [
    "present", "requires", "check", "merge", "respond", "admit", "serve",
];

/// `x.asked`, a function on heph's side. It sends on the package of the call, which a presenter sets to the
/// name of its op, and answers a little later.
struct Asked(Sender<String>);

#[async_trait::async_trait]
impl PluginFn for Asked {
    async fn call(&self, ctx: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        self.0.send(ctx.pkg.to_owned())?;
        tokio::time::sleep(Duration::from_millis(1)).await;
        Ok(FnOutcome::from(Value::Null()))
    }
}

/// The fixture's presenter `acts`, which does in each op what it is told.
pub(super) struct Acts {
    presenter: Arc<dyn CredentialPresenter>,
    /// The ops that called `x.asked`.
    asked: Receiver<String>,
    /// The plugin holds only a weak reference to it, so this keeps it alive.
    _functions: Arc<FunctionRegistry>,
}

impl Acts {
    pub(super) fn new() -> Self {
        let home = tempfile::tempdir().expect("heph's home");
        let slot = FunctionSlot::new();
        let given = Load {
            functions: slot.clone(),
            ..given("acts", home.path())
        };
        let mut loaded = load(&library(), &given, Handle::current()).expect("a plugin");
        let (asks, asked) = channel();
        let function = PluginFnDef {
            name: "asked".to_owned(),
            signature: FnSignature {
                positional: Vec::new(),
                named: Vec::new(),
                variadic: None,
                returns: ParamType::String,
            },
            doc: String::new(),
            func: Arc::new(Asked(asks)),
        };
        let mut functions = FunctionRegistry::default();
        let added = functions.insert("x", vec![function]);
        added.expect("heph's function");
        let functions = Arc::new(functions);
        assert!(slot.seal(&functions));
        Self {
            presenter: loaded.presenters.pop().expect("a presenter"),
            asked,
            _functions: functions,
        }
    }

    /// Asks `op`, which does what `told` says, and returns the `Debug` text of the answer. Every part of
    /// the question that may have a secret has [`SECRET`] in it.
    pub(super) async fn ask(&self, op: &str, told: &Json) -> anyhow::Result<String> {
        let (of, config) = (&self.presenter, told.clone());
        Ok(match op {
            "present" => {
                let request = PresentRequest {
                    config,
                    helper: Some(HelperCall {
                        command: "/bin/heph".into(),
                        args: Vec::new(),
                    }),
                    listener: Some(ListenerHandle {
                        address: "127.0.0.1:1".to_owned(),
                        secret: SECRET.to_owned(),
                    }),
                    deferred: [("//c:text".to_owned(), SECRET.to_owned())].into(),
                    ..request(secrets())
                };
                hides(&format!("{request:?}"));
                format!("{:?}", of.present(&request).await?)
            }
            "requires" => format!("{:?}", of.requires(&config).await?),
            "check" => {
                let request = CheckRequest {
                    credential: "//c:cred".to_owned(),
                    config,
                    env: BTreeMap::new(),
                    files: BTreeMap::new(),
                };
                format!("{:?}", of.check(&request).await?)
            }
            "merge" => {
                let entries = [("told", config.to_string()), ("k", SECRET.to_owned())];
                let section = ConfigSection {
                    claims: vec!["host".to_owned()],
                    entries: entries.map(|(k, v)| (k.to_owned(), v)).into(),
                };
                let part = MergePart {
                    credential: "//c:cred".to_owned(),
                    sections: vec![section],
                };
                let request = MergeRequest {
                    dir: "/run/c".into(),
                    parts: vec![part],
                };
                hides(&format!("{request:?}"));
                format!("{:?}", of.merge(&request).await?)
            }
            "respond" => {
                let request = RespondRequest {
                    operation: Some("get".to_owned()),
                    stdin: SECRET.to_owned(),
                    material: secrets(),
                    config: Some(config),
                };
                hides(&format!("{request:?}"));
                // The answer goes to the tool as it is, and has no `Debug` of its own.
                let answer = of.respond(&request).await?;
                assert_eq!(answer, SECRET.as_bytes());
                String::new()
            }
            "admit" => {
                let request = ServeRequest {
                    material: None,
                    ..asked(config)
                };
                format!("{:?}", of.admit(&request).await?)
            }
            other => {
                assert_eq!(other, "serve");
                let request = asked(config);
                hides(&format!("{request:?}"));
                format!("{:?}", of.serve(&request).await?)
            }
        })
    }
}

/// A request to the listener, admitted.
fn asked(config: Json) -> ServeRequest {
    ServeRequest {
        method: "POST".to_owned(),
        path: "/".to_owned(),
        query: Some(SECRET.to_owned()),
        headers: [("h".to_owned(), SECRET.to_owned())].into(),
        body: SECRET.into(),
        secret: SECRET.to_owned(),
        material: Some(secrets()),
        material_error: None,
        config,
    }
}

fn secrets() -> Material {
    let fields = ["token", "user"].map(|name| (name.to_owned(), SECRET.to_owned()));
    Material {
        fields: fields.into(),
        ..Material::default()
    }
}

fn presenter() -> Arc<dyn CredentialPresenter> {
    let loaded = loaded("presents").expect("a plugin");
    let [presenter] = <[_; 1]>::try_from(loaded.presenters)
        .ok()
        .expect("one presenter");
    presenter
}

fn material() -> Material {
    Material {
        fields: BTreeMap::from([("token".to_owned(), SECRET.to_owned())]),
        ..Material::default()
    }
}

fn request(material: Material) -> PresentRequest {
    PresentRequest {
        credential: "//c:cred".to_owned(),
        package: "c".to_owned(),
        material,
        config: serde_json::json!({}),
        deferred: BTreeMap::new(),
        dir: "/run/c".into(),
        files: BTreeMap::new(),
        helper: None,
        listener: None,
        credential_shims: BTreeMap::new(),
    }
}

/// Presents one variable and one file. heph has only one thread, which serves the call and waits for it.
#[tokio::test]
async fn a_credential_is_presented() {
    let presenter = presenter();
    assert_eq!(presenter.name(), "token");
    let decl = presenter.declaration();
    assert_eq!(decl.env, [EnvName::Exact("TOKEN".to_owned())]);
    assert_eq!(decl.files, ["token"]);

    let request = request(material());
    let presented = tokio::time::timeout(LONG, presenter.present(&request)).await;
    let rendered = presented.expect("it ends").expect("a presentation");
    assert_eq!(rendered.env["TOKEN"], SECRET);
    assert_eq!(rendered.files["token"], SECRET.as_bytes());
    hides(&format!("{rendered:?}"));

    // This presenter does not implement `requires`, so heph's default answers: the fields it accepts.
    let reads = presenter.requires(&serde_json::json!({})).await;
    assert_eq!(reads.expect("its fields"), decl.accepts);
}

#[tokio::test]
async fn a_presenters_failure_says_whose_it_is() {
    let why = presenter().present(&request(Material::default())).await;
    let why = why.expect_err("no token");
    let said = find_diagnostic(&why).expect("a diagnostic");
    assert_eq!(said.stage, Stage::Run);
    assert_eq!(said.plugin.as_deref(), Some("presents"));
    assert!(format!("{why:#}").contains("no token"), "{why:#}");
}

/// A presenter cannot do what it does not declare. heph sees that before it asks, and a call fails.
#[tokio::test]
async fn a_presenter_without_an_ability_is_not_asked() {
    let presenter = presenter();
    let said = presenter.declaration();
    let nothing = PresenterDecl::default();
    assert_eq!(said.responds, nothing.responds);
    assert_eq!(said.merges, nothing.merges);
    assert_eq!(said.listener, nothing.listener);
    let request = RespondRequest {
        operation: Some("get".to_owned()),
        stdin: String::new(),
        material: material(),
        config: Some(serde_json::json!({})),
    };
    let why = presenter.respond(&request).await;
    let why = why.expect_err("it is no helper");
    let says = "the plugin does not implement `credential_presenter.helper`: a credential presenter \
                cannot be used as a helper; its author has to add it";
    assert!(format!("{why:#}").contains(says), "{why:#}");
    error_hides(&why);
}

/// Each op asks heph while heph waits for the op. heph has only one thread, and the plugin has only one
/// free thread. The ops run one after the other, then all at once.
#[tokio::test]
async fn a_presenter_that_asks_heph_does_not_deadlock() {
    let acts = Acts::new();
    let all = async {
        let keeps = json!({"do": "keeps_threads"});
        let kept = acts.ask("present", &keeps).await;
        kept.expect("the plugin has one thread left");

        let asks = json!({"do": "asks"});
        for op in OPS {
            acts.ask(op, &asks).await.expect(op);
            assert_eq!(acts.asked.try_recv().as_deref(), Ok(op));
        }
        let ops = std::iter::repeat_n(OPS, 8).flatten();
        let at_once = ops.map(|op| acts.ask(op, &asks));
        let answers = futures::future::try_join_all(at_once).await;
        assert_eq!(answers.expect("the answers").len(), 8 * OPS.len());
        assert_eq!(acts.asked.try_iter().count(), 8 * OPS.len());
    };
    tokio::time::timeout(LONG, all).await.expect("no deadlock");
}

#[tokio::test]
async fn a_presenters_panic_says_whose_it_is_and_in_which_op() {
    let acts = Acts::new();
    // The presenter panics at once, or after it has waited.
    let when = ["panics", "panics_later"];
    for (op, when) in OPS.iter().flat_map(|op| when.map(|when| (op, when))) {
        let asked = tokio::time::timeout(LONG, acts.ask(op, &json!({"do": when}))).await;
        let why = asked.expect("it ends").expect_err("it panics");
        let why = format!("{why:#}");
        assert!(why.contains("plugin `acts` panicked"), "{why}");
        assert!(why.contains("credential presenter `acts`"), "{why}");
        assert!(why.contains(&format!("during {op}")), "{why}");
        assert!(why.contains("a panic in a presenter"), "{why}");
    }
    // The presenter still answers after its panics.
    let asks = json!({"do": "asks"});
    acts.ask("present", &asks).await.expect("an answer");
}

/// Asks `op`, and ends the call while it holds a port, a process, a file and a socket.
async fn stopped(acts: &Acts, op: &str, cancelled: bool) {
    let dir = tempfile::tempdir().expect("a directory");
    let at = |name: &str| dir.path().join(name);
    for name in ["held", "ended"] {
        std::fs::write(at(name), "").expect("a file");
    }
    let read = |name: &str| std::fs::read_to_string(at(name)).expect("a file");
    let token = StdCancellationToken::new();
    let waits = json!({"do": "waits", "dir": dir.path()});
    let mut call = Box::pin(acts.ask(op, &waits));
    let stop = async {
        while acts.asked.try_recv().is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        token.cancel();
    };
    tokio::select! {
        answer = &mut call => panic!("{op} has an answer: {answer:?}"),
        () = stop => {}
    }
    let held = read("held");
    let (port, pid) = held.split_once(' ').expect("what it holds");
    let port: u16 = port.parse().expect("a port");
    let pid: i32 = pid.parse().expect("a process");
    let connects = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    // SAFETY: signal 0 only asks whether there is such a process.
    let runs = || unsafe { libc::kill(pid, 0) } == 0;
    assert!(connects() && runs() && at("file").exists() && at("socket").exists());

    if cancelled {
        // As in heph: the code that waits for the answer sees the cancel and drops the call.
        tokio::select! {
            biased;
            () = hcore::hasync::Cancellable::cancelled(&token) => {}
            answer = call => panic!("{op} has an answer: {answer:?}"),
        }
    } else {
        drop(call);
    }
    // The port can stay open for longest. A process that another test starts at this moment inherits it,
    // until that process runs its own program.
    let ends = async {
        while read("ended").is_empty() || connects() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(LONG, ends).await.expect(op);
    assert!(!runs(), "{op}'s process still runs");
    assert!(!at("file").exists() && !at("socket").exists(), "{op}");
}

/// Runs every op with a secret in each place that may have one, for every way in which the op can end.
#[tokio::test]
async fn a_presenters_secrets_are_in_no_error_and_no_debug_output() {
    listen();
    let acts = Acts::new();
    hides(&format!("{:?}", acts.presenter.declaration()));
    for op in OPS {
        let answer = acts.ask(op, &json!({})).await;
        hides(&answer.expect(op));
        for goes in ["fails", "panics", "something else"] {
            let why = acts.ask(op, &json!({"do": goes})).await;
            error_hides(&why.expect_err(op));
        }
        stopped(&acts, op, false).await;
    }

    // First the plugin refuses its own answer, then heph refuses a request before it sends it.
    let not_its_name = json!({"shims": ["own"]});
    let why = acts.ask("present", &not_its_name).await;
    let why = why.expect_err("no such shim");
    assert!(
        format!("{why:#}").contains("this credential's is"),
        "{why:#}"
    );
    error_hides(&why);
    let listener = ListenerHandle {
        address: "nowhere".to_owned(),
        secret: SECRET.to_owned(),
    };
    let request = PresentRequest {
        listener: Some(listener),
        ..request(secrets())
    };
    let why = acts.presenter.present(&request).await;
    let why = why.expect_err("no such listener");
    assert!(format!("{why:#}").contains("nowhere"), "{why:#}");
    error_hides(&why);
    log_hides();
}

/// The port, the socket, the file and the process of a call are gone when the call has ended.
#[tokio::test]
async fn nothing_of_a_stopped_presentation_is_left() {
    let acts = Acts::new();
    for op in OPS {
        for cancelled in [false, true] {
            stopped(&acts, op, cancelled).await;
        }
        // The presenter still answers.
        acts.ask(op, &json!({})).await.expect(op);
    }
}
