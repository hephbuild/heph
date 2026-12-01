//! The engine as the BUILD-file LSP sees it (`EngineLsp`): every provider
//! answers, so a package with no BUILD file is listed with its targets; and a
//! code lens over the real engine, through the LSP loop itself, builds
//! nothing. Driven from a thread that has entered a runtime but is not one of
//! its workers, as the LSP's loop is.

use crate::inspect_file::{counted, entry, faulty, source_annotations};
use heph::engine::EngineLsp;
use heph::engine::fault_provider::{FactsFn, FaultProvider, Faults};
use heph::htaddr::parse_addr;
use heph::htmatcher::ListedFacts;
use heph::pluginexec;
use heph::pluginstatictarget::Target;
use hplugin::lsp::LspEngine as _;
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn bash(addr: &str) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "bash".to_string(),
        run: Some("echo ok > $OUT".to_string()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
        ..Default::default()
    }
}

#[test]
fn engine_lists_a_package_with_no_build_file() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let _rt = rt.enter();
    // `//gen/x:b` before `:a`: the listing sorts.
    let provider = FaultProvider::new(
        vec![bash("//gen/x:b"), bash("//gen/x:a"), bash("//other:c")],
        Faults::default(),
    )
    .expect("provider");
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace")
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .build()
        .expect("engine");
    assert!(
        !ws.dir.path().join("gen/x").exists(),
        "the package has no directory, let alone a BUILD file"
    );
    let lsp = EngineLsp::new(Arc::clone(&ws.engine));

    let packages = |prefix: &str| lsp.list_packages(prefix).expect("list_packages");
    let targets = |package: &str| lsp.list_targets(package).expect("list_targets");
    assert_eq!(packages("ge"), ["gen/x"]);
    assert_eq!(packages("gen/"), ["gen/x"]);
    assert_eq!(targets("gen/x"), ["a", "b"]);
    assert!(targets("gen").is_empty(), "a package, not a prefix");
}

/// How long the client waits for any one answer before calling it a hang.
const TIMEOUT: Duration = Duration::from_secs(60);

fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Send request `id` and wait for its answer, skipping whatever else the
/// server sends meanwhile.
fn request(client: &Connection, id: i32, method: &str, params: Value) -> Value {
    let id = RequestId::from(id);
    client
        .sender
        .send(Message::Request(Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        }))
        .expect("server hung up");
    loop {
        match client
            .receiver
            .recv_timeout(TIMEOUT)
            .expect("no answer within the timeout: the server hangs")
        {
            Message::Response(resp) if resp.id == id => {
                return resp
                    .response_result
                    .expect("the request answered with an error");
            }
            _ => {}
        }
    }
}

fn notify(client: &Connection, method: &str, params: Value) {
    client
        .sender
        .send(Message::Notification(Notification {
            method: method.to_string(),
            params,
        }))
        .expect("server hung up");
}

/// I6: a code lens over the real engine, asked through the LSP loop, builds
/// nothing — the annotated target is listed and read, but no driver parses
/// (so no def and no hash) and none runs.
#[test]
fn lsp_codelens_runs_nothing() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let _rt = rt.enter();
    let f = faulty(
        vec![counted("//p:src")],
        Faults {
            listed_facts: Some(FactsFn::new(|_, _| {
                Some(ListedFacts::default().with_annotation_keys(["heph.source"]))
            })),
            annotations: vec![(
                parse_addr("//p:src").expect("addr"),
                source_annotations(entry("test", &["*.go"])),
            )],
            ..Default::default()
        },
    )
    .expect("workspace");
    f.ws.write_file("p/x.go", "package p\n");
    let root = f.ws.engine.root().canonicalize().expect("canonical root");

    let (server, client) = Connection::memory();
    let engine: Arc<dyn hplugin::lsp::LspEngine> =
        Arc::new(EngineLsp::new(Arc::clone(&f.ws.engine)));
    let handle = rt.handle().clone();
    let loop_thread = std::thread::spawn(move || {
        let _rt = handle.enter();
        plugin_buildfile::pluginbuildfile::lsp_run_with(
            server,
            engine,
            plugin_buildfile::pluginbuildfile::LspRunOptions::default(),
        )
    });

    request(
        &client,
        1,
        "initialize",
        json!({
            "processId": null,
            "rootUri": file_uri(&root),
            "workspaceFolders": [{"uri": file_uri(&root), "name": "ws"}],
            "capabilities": {},
        }),
    );
    notify(&client, "initialized", json!({}));
    let lenses = request(
        &client,
        2,
        "textDocument/codeLens",
        json!({"textDocument": {"uri": file_uri(&root.join("p/x.go"))}}),
    );
    let lenses = lenses.as_array().expect("codeLens answers an array");
    assert_eq!(
        lenses.len(),
        1,
        "one file-level lens for //p:src: {lenses:?}"
    );
    assert_eq!(lenses[0]["command"]["command"], "heph.runAction");
    assert_eq!(f.parses.load(Ordering::SeqCst), 0, "no def, so no hash");
    assert_eq!(f.runs.load(Ordering::SeqCst), 0, "no driver ran");

    request(&client, 3, "shutdown", Value::Null);
    notify(&client, "exit", Value::Null);
    loop_thread
        .join()
        .expect("the LSP loop panicked")
        .expect("the LSP loop failed");
}
